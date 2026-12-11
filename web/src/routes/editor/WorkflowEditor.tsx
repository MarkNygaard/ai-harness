import { NotifyMeButton } from "@/components/notifications/NotifyMeButton";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  Link,
  useNavigate,
  useParams,
  useSearchParams,
} from "react-router-dom";
import { useImprovements } from "@/lib/improvements";
import {
  addEdge,
  Background,
  BackgroundVariant,
  Controls,
  ReactFlow,
  ReactFlowProvider,
  useEdgesState,
  useNodesState,
  useReactFlow,
  type Connection,
  type Edge,
  type EdgeChange,
  type Node,
  type NodeChange,
  type NodeTypes,
} from "@xyflow/react";
import "@xyflow/react/dist/style.css";
import {
  Check,
  ChevronDown,
  Copy,
  History,
  LayoutGrid,
  Loader2,
  MoreHorizontal,
  PanelLeft,
  RotateCcw,
  Save,
  FileText,
  FoldVertical,
  Group,
  Lightbulb,
  Settings2,
  UnfoldVertical,
  Trash2,
  TriangleAlert,
} from "lucide-react";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { SettingsShell } from "@/components/SettingsShell";
import { Input } from "@/components/ui/input";
import { Button } from "@/components/ui/button";
import { Badge } from "@/components/ui/badge";
import {
  useCatalog,
  useResetWorkflow,
  useSaveWorkflow,
  useValidateWorkflow,
  useWorkflowList,
  useWorkflowSource,
} from "@/lib/authoring";
import { fromYaml, toYaml } from "@/lib/workflow-yaml";
import type {
  EditorNode,
  EditorWorkflow,
  NodeKindId,
  PrebuiltStep,
  WorkflowUi,
} from "@/types/authoring";
import { EditorNode as EditorNodeView } from "@/components/editor/EditorNode";
import {
  EditorGroupBox,
  EditorGroupNode,
} from "@/components/editor/EditorGroup";
import { EditorActionsContext } from "@/components/editor/context";
import {
  DRAG_PREBUILT,
  DRAG_SAVED,
  Palette,
} from "@/components/editor/Palette";
import { Outline } from "@/components/editor/Outline";
import { PropertiesDrawer } from "@/components/editor/PropertiesDrawer";
import { Tabs, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { highlightEdges } from "@/lib/edge-highlight";
import { VersionHistoryDialog } from "@/components/editor/VersionHistoryDialog";
import { WorkflowDescriptionDrawer } from "@/components/editor/WorkflowDescriptionDrawer";
import { WorkflowImprovementsDrawer } from "@/components/editor/WorkflowImprovementsDrawer";
import { WorkflowSettingsDrawer } from "@/components/editor/WorkflowSettingsDrawer";
import {
  type CanvasNode,
  type EditorGroupData,
  type EditorNodeData,
  type Exit,
  type XY,
  display,
  edgeId,
  exitsOfWhen,
  fromGraph,
  groupsOf,
  isFoldEdge,
  layout,
  makeNode,
  syncRouteExits,
  whenOfExits,
  toGraph,
} from "@/components/editor/graph";
import { foldedId, isGroupId } from "@/lib/step-groups";
import { emptyNode, prebuiltNode } from "@/lib/workflow-yaml";
import { useTheme } from "@/lib/theme";

const nodeTypes: NodeTypes = {
  editor: EditorNodeView,
  foldedGroup: EditorGroupNode,
  groupBox: EditorGroupBox,
};

interface Meta {
  name: string;
  description?: string;
  provider?: string;
  model?: string;
  ui?: WorkflowUi | null;
  improvements?: EditorWorkflow["improvements"];
  // No control for this yet; carried so a save from the canvas keeps it.
  handles_epics?: boolean;
}

function Editor() {
  // React Flow paints its own controls and edges, so it has to be told
  // which theme is active rather than inheriting it from the page.
  const { resolved } = useTheme();
  const { name: routeName = null } = useParams();
  // `?node=<id>` opens the editor on that step, as the Improvements page
  // links to the step a suggestion is about.
  const [searchParams] = useSearchParams();
  const wantedNode = searchParams.get("node");
  const openSuggestions = useImprovements(
    { workflow: routeName ?? undefined, status: "new" },
    !!routeName,
  ).data?.suggestions.length;
  const catalog = useCatalog();
  const source = useWorkflowSource(routeName);
  // Every name already in use here, so "Save as a copy" can refuse one that
  // would replace an existing workflow rather than sit beside it.
  const existing = useWorkflowList();
  const validate = useValidateWorkflow();
  const save = useSaveWorkflow();
  const reset = useResetWorkflow();
  const navigate = useNavigate();
  const { screenToFlowPosition, fitView } = useReactFlow();

  const [nodes, setNodes, onNodesChange] = useNodesState<Node<EditorNodeData>>(
    [],
  );
  const [edges, setEdges, onEdgesChange] = useEdgesState<Edge>([]);
  const [meta, setMeta] = useState<Meta>({
    name: routeName ?? "untitled-workflow",
  });
  // Which groups are folded into one step, and where each folded one sits.
  // How the canvas is being looked at, not part of the workflow: nothing here
  // is saved.
  const [folded, setFolded] = useState<ReadonlySet<string>>(new Set());
  const [foldedAt, setFoldedAt] = useState<Record<string, XY>>({});
  const [selectedId, setSelectedId] = useState<string | null>(null);
  // The step pointed at, on the canvas or in the outline: its edges stand out.
  const [hoverId, setHoverId] = useState<string | null>(null);
  // The left panel: blocks to add, or the outline of what is there. A workflow
  // that has steps opens on its outline; a new one on the blocks.
  const [leftTab, setLeftTab] = useState<"blocks" | "outline">("blocks");
  // The right-hand panels (node inspector, description, UI block,
  // improvements) are mutually exclusive — only one drawer is ever open.
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [descriptionOpen, setDescriptionOpen] = useState(false);
  const [improvementsOpen, setImprovementsOpen] = useState(false);
  const [historyOpen, setHistoryOpen] = useState(false);
  const loadedFor = useRef<string | null>(null);

  // Load an existing workflow once its source arrives.
  useEffect(() => {
    if (!source.data || loadedFor.current === source.data.name) return;
    const wf = fromYaml(source.data.yaml);
    const g = toGraph(wf);
    // Groups open folded, which is what makes a large workflow readable at
    // all. The one holding the step this link points at opens unfolded.
    const wanted = wf.nodes.find((n) => n.id === wantedNode)?.group;
    const fold = new Set(
      [...groupsOf(g.nodes).keys()].filter((name) => name !== wanted),
    );
    const laid = layout(g.nodes, g.edges, fold);
    setNodes(laid.nodes);
    setEdges(g.edges);
    setFolded(fold);
    setFoldedAt(laid.folded);
    setLeftTab(wf.nodes.length > 0 ? "outline" : "blocks");
    setMeta({
      name: wf.name,
      description: wf.description,
      provider: wf.provider,
      model: wf.model,
      ui: wf.ui,
      improvements: wf.improvements,
      handles_epics: wf.handles_epics,
    });
    if (wantedNode && wf.nodes.some((n) => n.id === wantedNode)) {
      setSelectedId(wantedNode);
    }
    loadedFor.current = source.data.name;
  }, [source.data, setNodes, setEdges, wantedNode]);

  const currentWorkflow = useCallback(
    () => fromGraph(nodes, edges, meta),
    [nodes, edges, meta],
  );

  // Built-in names count as taken: saving over one replaces it for this
  // harness, which is precisely what "save a copy" is meant to avoid.
  const taken = useMemo(
    () => new Set((existing.data ?? []).map((w) => w.name)),
    [existing.data],
  );

  // Debounced live validation against the server.
  const validateRef = useRef(validate.mutate);
  validateRef.current = validate.mutate;
  useEffect(() => {
    if (nodes.length === 0) return;
    const t = setTimeout(() => {
      validateRef.current(toYaml(currentWorkflow()));
    }, 600);
    return () => clearTimeout(t);
  }, [nodes, edges, meta, currentWorkflow]);

  const onConnect = useCallback(
    (c: Connection) => {
      if (c.source === c.target || !c.source || !c.target) return;
      const { source, target, sourceHandle } = c;
      setEdges((eds) =>
        addEdge(
          {
            ...c,
            id: edgeId(source, target, sourceHandle),
            style: {
              stroke: "var(--muted-foreground)",
              strokeWidth: 1.5,
              opacity: 0.5,
            },
          },
          // A plain edge is one per pair. A route's exits add up: a step can
          // be reached through `task` and through `piece`, but not also
          // unconditionally.
          eds.filter(
            (e) =>
              !(
                e.source === source &&
                e.target === target &&
                (sourceHandle == null ||
                  e.sourceHandle == null ||
                  e.sourceHandle === sourceHandle)
              ),
          ),
        ),
      );
      // Leaving a route through an exit is what puts the step on that route.
      // Another exit of a step already on a route widens it; a hand-written
      // condition is replaced, as before.
      if (sourceHandle != null) {
        setNodes((nds) =>
          nds.map((n) => {
            if (n.id !== target) return n;
            const exits = exitsOfWhen(n.data.node.when) ?? [];
            const has = exits.some(
              ([s, r]) => s === source && r === sourceHandle,
            );
            const when = whenOfExits(
              has ? exits : [...exits, [source, sourceHandle]],
            );
            return { ...n, data: { node: { ...n.data.node, when } } };
          }),
        );
      }
    },
    [setEdges, setNodes],
  );

  // Removing an edge that left a route through an exit also removes that
  // exit's clause from the step's `when:`; a hand-written condition stays.
  const onEdgesChangeWithRoutes = useCallback(
    (all: EdgeChange<Edge>[]) => {
      // A folded group's edges are drawn, not real: nothing to change.
      const changes = all.filter((ch) => !("id" in ch && isFoldEdge(ch.id)));
      // target -> the exits removed from it
      const removed = new Map<string, Exit[]>();
      for (const ch of changes) {
        if (ch.type !== "remove") continue;
        const e = edges.find((x) => x.id === ch.id);
        if (e?.sourceHandle != null)
          removed.set(e.target, [
            ...(removed.get(e.target) ?? []),
            [e.source, e.sourceHandle],
          ]);
      }
      if (removed.size)
        setNodes((nds) =>
          nds.map((n) => {
            const gone = removed.get(n.id);
            const exits = gone && exitsOfWhen(n.data.node.when);
            if (!gone || !exits) return n;
            const when = whenOfExits(
              exits.filter(
                ([s, r]) => !gone.some(([gs, gr]) => gs === s && gr === r),
              ),
            );
            return { ...n, data: { node: { ...n.data.node, when } } };
          }),
        );
      onEdgesChange(changes);
    },
    [edges, onEdgesChange, setNodes],
  );

  const uniqueId = useCallback(
    (base: string) => {
      const ids = new Set(nodes.map((n) => n.id));
      if (!ids.has(base)) return base;
      let i = 2;
      while (ids.has(`${base}-${i}`)) i += 1;
      return `${base}-${i}`;
    },
    [nodes],
  );

  const addNode = useCallback(
    (kind: NodeKindId, pos?: { x: number; y: number }) => {
      const id = uniqueId(kind);
      const node = emptyNode(kind, id);
      const position = pos ?? {
        x: 80 + nodes.length * 36,
        y: 100 + nodes.length * 36,
      };
      setNodes((nds) => [...nds, makeNode(node, position.x, position.y)]);
      setSelectedId(id);
    },
    [nodes.length, setNodes, uniqueId],
  );
  const addPrebuiltNode = useCallback(
    (step: PrebuiltStep, pos?: { x: number; y: number }) => {
      const id = uniqueId(step.node.id);
      const node = prebuiltNode(step, id);
      const position = pos ?? {
        x: 80 + nodes.length * 36,
        y: 100 + nodes.length * 36,
      };
      setNodes((nds) => [...nds, makeNode(node, position.x, position.y)]);
      setSelectedId(id);
    },
    [nodes.length, setNodes, uniqueId],
  );
  const onDrop = useCallback(
    (e: React.DragEvent) => {
      e.preventDefault();
      const pos = screenToFlowPosition({ x: e.clientX, y: e.clientY });
      const prebuiltId = e.dataTransfer.getData(DRAG_PREBUILT);
      if (prebuiltId) {
        const step = catalog.data?.prebuilt_steps?.find(
          (s) => s.id === prebuiltId,
        );
        if (step) addPrebuiltNode(step, pos);
        return;
      }
      // A saved step inserts the same way: as a copy with a fresh id.
      const savedId = e.dataTransfer.getData(DRAG_SAVED);
      if (savedId) {
        const step = catalog.data?.saved_steps?.find((s) => s.id === savedId);
        if (step) addPrebuiltNode(step, pos);
        return;
      }
      const kind = e.dataTransfer.getData(
        "application/harness-node-kind",
      ) as NodeKindId;
      if (kind) addNode(kind, pos);
    },
    [addNode, addPrebuiltNode, catalog.data, screenToFlowPosition],
  );

  const deleteNode = useCallback(
    (id: string) => {
      setNodes((nds) => nds.filter((n) => n.id !== id));
      setEdges((eds) => eds.filter((e) => e.source !== id && e.target !== id));
      setSelectedId((cur) => (cur === id ? null : cur));
    },
    [setNodes, setEdges],
  );

  // Update the selected node; renaming rewrites its edges too.
  const updateNode = useCallback(
    (next: EditorNode) => {
      const oldId = selectedId;
      if (!oldId) return;
      const prev = nodes.find((n) => n.id === oldId)?.data.node;
      if (prev?.route) {
        const synced = syncRouteExits(prev, next, nodes, edges);
        setNodes(synced.nodes);
        setEdges(synced.edges);
      }
      if (next.id !== oldId) {
        setNodes((nds) =>
          nds.map((n) =>
            n.id === oldId ? { ...n, id: next.id, data: { node: next } } : n,
          ),
        );
        setEdges((eds) =>
          eds.map((e) => {
            const source = e.source === oldId ? next.id : e.source;
            const target = e.target === oldId ? next.id : e.target;
            return {
              ...e,
              source,
              target,
              id: edgeId(source, target, e.sourceHandle),
            };
          }),
        );
        setSelectedId(next.id);
      } else {
        setNodes((nds) =>
          nds.map((n) => (n.id === oldId ? { ...n, data: { node: next } } : n)),
        );
      }
    },
    [selectedId, nodes, edges, setNodes, setEdges],
  );

  /** Lay the canvas out again with these groups folded, and make it so. */
  const arrange = useCallback(
    (nds: Node<EditorNodeData>[], fold: ReadonlySet<string>) => {
      const laid = layout(nds, edges, fold);
      setNodes(laid.nodes);
      setFolded(fold);
      setFoldedAt(laid.folded);
    },
    [edges, setNodes],
  );

  const tidy = useCallback(
    () => arrange(nodes, folded),
    [arrange, nodes, folded],
  );

  /** Bring some steps into view, or the whole canvas, once it has re-drawn. */
  const show = useCallback(
    (ids?: string[]) => {
      requestAnimationFrame(() =>
        requestAnimationFrame(() => {
          void fitView({
            duration: 300,
            maxZoom: 1,
            padding: ids ? 0.3 : 0.1,
            nodes: ids?.map((id) => ({ id })),
          });
        }),
      );
    },
    [fitView],
  );

  // Folding hides a group's steps behind one; unfolding brings them back and
  // moves the view to them. Either way the canvas is laid out again, since the
  // room the group takes has changed.
  const toggleGroup = useCallback(
    (name: string) => {
      const fold = new Set(folded);
      const unfold = fold.has(name);
      if (unfold) fold.delete(name);
      else fold.add(name);
      const members = nodes.filter((n) => n.data.node.group === name);
      arrange(
        // A hidden step left selected could be deleted without being seen.
        unfold
          ? nodes
          : nodes.map((n) =>
              n.data.node.group === name && n.selected
                ? { ...n, selected: false }
                : n,
            ),
        fold,
      );
      if (!unfold && members.some((n) => n.id === selectedId))
        setSelectedId(null);
      show(unfold ? members.map((n) => n.id) : undefined);
    },
    [arrange, folded, nodes, selectedId, show],
  );

  const foldAll = useCallback(
    (fold: boolean) => {
      arrange(
        fold
          ? nodes.map((n) => (n.selected ? { ...n, selected: false } : n))
          : nodes,
        new Set(fold ? groupsOf(nodes).keys() : []),
      );
      if (fold) setSelectedId(null);
      show();
    },
    [arrange, nodes, show],
  );

  /** Put `group` on the steps `pick` chooses (or take it off: `undefined`). */
  const setGroup = useCallback(
    (pick: (n: Node<EditorNodeData>) => boolean, group: string | undefined) => {
      setNodes((nds) =>
        nds.map((n) =>
          pick(n) ? { ...n, data: { node: { ...n.data.node, group } } } : n,
        ),
      );
    },
    [setNodes],
  );

  const renameGroup = useCallback(
    (name: string) => {
      const next = window.prompt("Rename this group", name)?.trim();
      if (!next || next === name) return;
      setGroup((n) => n.data.node.group === name, next.slice(0, 48));
    },
    [setGroup],
  );

  const ungroup = useCallback(
    (name: string) => setGroup((n) => n.data.node.group === name, undefined),
    [setGroup],
  );

  const selectedSteps = useMemo(
    () => nodes.filter((n) => n.selected).map((n) => n.id),
    [nodes],
  );
  const groupSelected = useCallback(() => {
    const name = window
      .prompt(
        `Name the group for ${selectedSteps.length === 1 ? "this step" : `these ${selectedSteps.length} steps`}. An existing name adds them to that group.`,
      )
      ?.trim();
    if (!name) return;
    const ids = new Set(selectedSteps);
    setGroup((n) => ids.has(n.id), name.slice(0, 48));
  }, [selectedSteps, setGroup]);

  // What the canvas draws: the steps, with folded groups standing in for
  // theirs and boxes round the rest.
  const shown = useMemo(
    () => display(nodes, edges, folded, foldedAt),
    [nodes, edges, folded, foldedAt],
  );
  const groupNames = useMemo(() => [...groupsOf(nodes).keys()], [nodes]);

  // The edges of the step pointed at stand out, or of the selected step when
  // nothing is. A step inside a folded group is drawn as the group's.
  const shownEdges = useMemo(() => {
    const id = hoverId ?? selectedId;
    const group = nodes.find((n) => n.id === id)?.data.node.group;
    return highlightEdges(
      shown.edges,
      id && group && folded.has(group) ? foldedId(group) : id,
    );
  }, [shown.edges, hoverId, selectedId, nodes, folded]);

  // The steps as the outline lists them, each with what it depends on.
  const outlineSteps = useMemo(
    () => fromGraph(nodes, edges, { name: "" }).nodes,
    [nodes, edges],
  );

  // From the outline: select a step and bring it into view, unfolding its
  // group first if that is where it is.
  const goToStep = useCallback(
    (id: string) => {
      const group = nodes.find((n) => n.id === id)?.data.node.group;
      if (group && folded.has(group)) {
        const fold = new Set(folded);
        fold.delete(group);
        arrange(nodes, fold);
      }
      setSettingsOpen(false);
      setDescriptionOpen(false);
      setImprovementsOpen(false);
      setSelectedId(id);
      show([id]);
    },
    [arrange, folded, nodes, show],
  );

  // A group's box and its folded step are drawn from the steps, so a change to
  // one is not a change to the workflow. Dragging a folded step moves it.
  const onNodesChangeWithGroups = useCallback(
    (changes: NodeChange<CanvasNode>[]) => {
      const real: NodeChange<Node<EditorNodeData>>[] = [];
      for (const ch of changes) {
        if (!("id" in ch) || !isGroupId(ch.id)) {
          real.push(ch as NodeChange<Node<EditorNodeData>>);
          continue;
        }
        if (ch.type !== "position" || !ch.position) continue;
        const at = ch.position;
        const name = [...folded].find((f) => foldedId(f) === ch.id);
        if (name) setFoldedAt((prev) => ({ ...prev, [name]: at }));
      }
      if (real.length) onNodesChange(real);
    },
    [folded, onNodesChange],
  );

  const doSave = useCallback(() => {
    save.mutate({ name: meta.name, yaml: toYaml(currentWorkflow()) });
  }, [save, meta.name, currentWorkflow]);

  /**
   * Save under a new name, leaving the original where it is.
   *
   * Plain Save on a built-in *replaces* it: the file is written at the same
   * name, resolution prefers it, and every Linear binding and trigger pointing
   * at that name now runs your version. That is usually what somebody wants —
   * it is how you customise the pipeline without repointing anything — but not
   * always. Wanting a variant beside the original had no way to say so, short
   * of editing the name field and hoping you understood the difference.
   *
   * The new name is checked against what is already here, because saving over
   * an existing workflow is the same silent replacement by another route.
   */
  const doSaveAsCopy = useCallback(() => {
    const suggested = `${meta.name}-copy`;
    const name = window.prompt(
      `Save a copy under a new name. The original ${meta.name} is left alone.`,
      suggested,
    );
    if (name === null) return;
    const trimmed = name.trim();
    if (!trimmed) return;
    if (trimmed === meta.name) {
      window.alert(
        `That is the name it already has. Saving under it would replace ${meta.name} rather than copy it.`,
      );
      return;
    }
    if (taken.has(trimmed)) {
      window.alert(
        `There is already a workflow called ${trimmed}. Pick another name — saving over it would replace it.`,
      );
      return;
    }
    save.mutate(
      { name: trimmed, yaml: toYaml({ ...currentWorkflow(), name: trimmed }) },
      // Follow the copy: staying on the original would leave the editor showing
      // a workflow that is not the one just saved.
      {
        onSuccess: () =>
          navigate(`/settings/workflows/${encodeURIComponent(trimmed)}`),
      },
    );
  }, [save, meta.name, currentWorkflow, navigate, taken]);

  // Discard the project override and reload the bundled default. Clearing
  // `loadedFor` lets the load effect re-run once the refetched source arrives.
  const doReset = useCallback(() => {
    if (!routeName) return;
    if (
      !window.confirm(
        `Reset "${routeName}" to its bundled default? The project copy goes under Recently deleted on the Workflows page for 14 days.`,
      )
    )
      return;
    reset.mutate(routeName, {
      onSuccess: () => {
        loadedFor.current = null;
      },
    });
  }, [reset, routeName]);

  // Delete a custom workflow (no bundled default to fall back to). Same DELETE
  // endpoint as reset; afterward there's nothing to load, so leave the editor.
  const doDelete = useCallback(() => {
    if (!routeName) return;
    if (
      !window.confirm(
        `Delete the custom workflow "${routeName}"? It stays under Recently deleted on the Workflows page for 14 days, where it can be restored.`,
      )
    )
      return;
    reset.mutate(routeName, {
      onSuccess: () => navigate("/settings/workflows"),
    });
  }, [reset, routeName, navigate]);

  const selectedNode = useMemo(
    () => nodes.find((n) => n.id === selectedId)?.data.node ?? null,
    [nodes, selectedId],
  );

  const actions = useMemo(
    () => ({
      onConfigure: setSelectedId,
      onDelete: deleteNode,
      selectedId,
      onToggleGroup: toggleGroup,
      onRenameGroup: renameGroup,
      onUngroup: ungroup,
    }),
    [deleteNode, selectedId, toggleGroup, renameGroup, ungroup],
  );

  // The `Settings / Workflows /` trail comes from the settings frame; the
  // last crumb is the name itself, editable in place.
  const editorTitle = (
    <span className="flex min-w-0 items-center gap-2">
      <Input
        className="h-7 w-56 font-mono text-[12px]"
        value={meta.name}
        onChange={(e) => setMeta((m) => ({ ...m, name: e.target.value }))}
        placeholder="workflow-name"
        aria-label="Workflow name"
      />
      {source.data?.source === "bundled" && (
        <Badge
          variant="outline"
          // The consequence, not just the mechanism. "Creates a project copy"
          // describes what happens; what matters is what stops happening —
          // the copy is frozen at today's version and later improvements to
          // the built-in one no longer reach this harness.
          title="Saving makes a copy that shadows the built-in one. The copy stops picking up future improvements until you reset it."
        >
          bundled
        </Badge>
      )}
    </span>
  );

  /** Open one of the workflow's side panels, closing whatever else is open. */
  const openPanel = (panel: "description" | "ui" | "improvements") => {
    setSelectedId(null);
    setDescriptionOpen(panel === "description");
    setSettingsOpen(panel === "ui");
    setImprovementsOpen(panel === "improvements");
  };
  const savedHere = source.data?.source === "project";
  const canSave = !(
    save.isPending ||
    validate.data?.valid === false ||
    nodes.length === 0
  );

  // Five things at most: whether it is valid, following it, its settings,
  // everything occasional, and Save — the one action the page is for.
  const editorActions = (
    <>
      <ValidationStatus
        pending={validate.isPending}
        valid={validate.data?.valid}
        error={validate.data?.error ?? null}
        count={validate.data?.nodes.length}
        warnings={validate.data?.warnings ?? []}
      />
      {/* A workflow's runs are what people follow; a new one has none yet. */}
      {routeName && (
        <NotifyMeButton
          compact
          scope="workflow"
          value={routeName}
          name={routeName}
        />
      )}
      <DropdownMenu>
        <DropdownMenuTrigger
          render={
            <Button
              variant="outline"
              size="sm"
              title="This workflow's description, navigation and improvement suggestions"
            />
          }
        >
          <Settings2 className="h-3.5 w-3.5" />
          Workflow
          {openSuggestions ? (
            <Badge variant="secondary" className="tabular-nums">
              {openSuggestions}
            </Badge>
          ) : null}
          <ChevronDown className="h-3.5 w-3.5 text-muted-foreground" />
        </DropdownMenuTrigger>
        <DropdownMenuContent align="end" className="min-w-60">
          <DropdownMenuItem onClick={() => openPanel("description")}>
            <FileText />
            Description
          </DropdownMenuItem>
          <DropdownMenuItem onClick={() => openPanel("ui")}>
            <PanelLeft />
            Navigation and report
          </DropdownMenuItem>
          <DropdownMenuItem onClick={() => openPanel("improvements")}>
            <Lightbulb />
            Improvements
            <span className="ml-auto text-xs tabular-nums text-muted-foreground">
              {meta.improvements?.every
                ? `every ${meta.improvements.every} runs`
                : "off"}
            </span>
          </DropdownMenuItem>
          {openSuggestions ? (
            <DropdownMenuItem
              render={
                <Link
                  to={`/improvements?workflow=${encodeURIComponent(meta.name)}`}
                />
              }
            >
              <span className="pl-6">
                {openSuggestions} open{" "}
                {openSuggestions === 1 ? "suggestion" : "suggestions"}
              </span>
            </DropdownMenuItem>
          ) : null}
        </DropdownMenuContent>
      </DropdownMenu>
      <DropdownMenu>
        <DropdownMenuTrigger
          render={
            <Button
              variant="outline"
              size="icon-sm"
              aria-label="More actions"
              title="More actions"
            />
          }
        >
          <MoreHorizontal className="h-3.5 w-3.5" />
        </DropdownMenuTrigger>
        <DropdownMenuContent align="end" className="min-w-52">
          <DropdownMenuItem onClick={tidy} disabled={nodes.length === 0}>
            <LayoutGrid />
            Tidy layout
          </DropdownMenuItem>
          <DropdownMenuItem
            onClick={groupSelected}
            disabled={selectedSteps.length === 0}
            title="Shift-drag on the canvas to select several steps, then put them in one group: a box that folds into a single step."
          >
            <Group />
            {selectedSteps.length > 1
              ? `Group ${selectedSteps.length} selected steps`
              : "Group selected step"}
          </DropdownMenuItem>
          {/* With some folded and some not, both are useful. */}
          {groupNames.some((name) => !folded.has(name)) && (
            <DropdownMenuItem onClick={() => foldAll(true)}>
              <FoldVertical />
              Fold all groups
            </DropdownMenuItem>
          )}
          {groupNames.some((name) => folded.has(name)) && (
            <DropdownMenuItem onClick={() => foldAll(false)}>
              <UnfoldVertical />
              Unfold all groups
            </DropdownMenuItem>
          )}
          {/* Only once there is something to copy. On a new workflow there is
              no original to leave alone, so the choice would be meaningless. */}
          {routeName && (
            <DropdownMenuItem onClick={doSaveAsCopy} disabled={!canSave}>
              <Copy />
              Save as a copy
            </DropdownMenuItem>
          )}
          {/* Only a workflow saved here has a history; a built-in one is the
              binary's, until somebody saves over it. */}
          {routeName && savedHere && (
            <DropdownMenuItem onClick={() => setHistoryOpen(true)}>
              <History />
              History
            </DropdownMenuItem>
          )}
          {savedHere && (
            <>
              <DropdownMenuSeparator />
              {source.data?.has_bundled_default ? (
                <DropdownMenuItem
                  variant="destructive"
                  onClick={doReset}
                  disabled={reset.isPending}
                >
                  <RotateCcw />
                  {reset.isPending ? "Resetting…" : "Reset to default"}
                </DropdownMenuItem>
              ) : (
                <DropdownMenuItem
                  variant="destructive"
                  onClick={doDelete}
                  disabled={reset.isPending}
                >
                  <Trash2 />
                  {reset.isPending ? "Deleting…" : "Delete workflow"}
                </DropdownMenuItem>
              )}
            </>
          )}
        </DropdownMenuContent>
      </DropdownMenu>
      {/* Opened from the menu above. Clearing `loadedFor` reloads the
          restored version, as Reset does. */}
      {routeName && savedHere && (
        <VersionHistoryDialog
          name={routeName}
          open={historyOpen}
          onOpenChange={setHistoryOpen}
          onRestored={() => {
            loadedFor.current = null;
          }}
        />
      )}
      <Button
        size="sm"
        onClick={doSave}
        disabled={!canSave}
        title={
          source.data?.source === "bundled"
            ? "Replaces the built-in workflow of this name for this harness"
            : undefined
        }
      >
        <Save className="h-3.5 w-3.5" />
        {save.isPending ? "Saving…" : save.isSuccess ? "Saved" : "Save"}
      </Button>
    </>
  );

  return (
    <SettingsShell
      title={editorTitle}
      parents={[{ label: "Workflows", to: "/settings/workflows" }]}
      actions={editorActions}
    >
      <div className="flex h-full min-h-0 flex-col">
        {save.isError && (
          <div className="flex-none border-b border-border bg-destructive/10 px-4 py-1.5 text-xs text-destructive">
            {save.error.message}
          </div>
        )}
        <div className="flex min-h-0 flex-1">
          <div className="flex w-60 flex-none flex-col border-r border-border bg-card">
            <Tabs
              value={leftTab}
              onValueChange={(v) => setLeftTab(v as "blocks" | "outline")}
              className="flex-none border-b border-border p-2"
            >
              <TabsList className="w-full">
                <TabsTrigger value="outline">
                  Outline
                  <span className="text-xs tabular-nums text-muted-foreground">
                    {nodes.length}
                  </span>
                </TabsTrigger>
                <TabsTrigger value="blocks">Blocks</TabsTrigger>
              </TabsList>
            </Tabs>
            {leftTab === "outline" ? (
              <Outline
                nodes={outlineSteps}
                folded={folded}
                selectedId={selectedId}
                onGo={goToStep}
                onHover={setHoverId}
                onToggleGroup={toggleGroup}
              />
            ) : (
              <Palette
                kinds={catalog.data?.node_kinds ?? []}
                prebuilt={catalog.data?.prebuilt_steps ?? []}
                saved={catalog.data?.saved_steps ?? []}
                onAdd={(k) => addNode(k)}
                onAddPrebuilt={(s) => addPrebuiltNode(s)}
              />
            )}
          </div>
          <div
            className="min-w-0 flex-1"
            onDrop={onDrop}
            onDragOver={(e) => e.preventDefault()}
          >
            <EditorActionsContext.Provider value={actions}>
              <ReactFlow
                nodes={shown.nodes}
                edges={shownEdges}
                nodeTypes={nodeTypes}
                onNodesChange={onNodesChangeWithGroups}
                onEdgesChange={onEdgesChangeWithRoutes}
                onConnect={onConnect}
                onNodeClick={(_e, n) => {
                  if (n.type === "foldedGroup") {
                    toggleGroup((n.data as EditorGroupData).name);
                    return;
                  }
                  if (n.type !== "editor") return;
                  setSettingsOpen(false);
                  setSelectedId(n.id);
                }}
                onNodeMouseEnter={(_e, n) => {
                  if (n.type !== "groupBox") setHoverId(n.id);
                }}
                onNodeMouseLeave={() => setHoverId(null)}
                onPaneClick={() => setSelectedId(null)}
                fitView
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
                <Controls
                  showInteractive={false}
                  className="border-border! bg-card!"
                />
              </ReactFlow>
            </EditorActionsContext.Provider>
          </div>
          {selectedNode ? (
            <PropertiesDrawer
              node={selectedNode}
              catalog={catalog.data}
              workflowProvider={meta.provider}
              workflowModel={meta.model}
              groups={groupNames}
              onChange={updateNode}
              onClose={() => setSelectedId(null)}
            />
          ) : descriptionOpen ? (
            <WorkflowDescriptionDrawer
              description={meta.description}
              onChange={(next) => setMeta((m) => ({ ...m, description: next }))}
              onClose={() => setDescriptionOpen(false)}
            />
          ) : settingsOpen ? (
            <WorkflowSettingsDrawer
              ui={meta.ui}
              nodeIds={nodes.map((n) => n.id)}
              onChange={(next) => setMeta((m) => ({ ...m, ui: next }))}
              onClose={() => setSettingsOpen(false)}
            />
          ) : improvementsOpen ? (
            <WorkflowImprovementsDrawer
              improvements={meta.improvements}
              onChange={(next) =>
                setMeta((m) => ({ ...m, improvements: next }))
              }
              onClose={() => setImprovementsOpen(false)}
            />
          ) : null}
        </div>
      </div>
    </SettingsShell>
  );
}

function ValidationStatus({
  pending,
  valid,
  error,
  count,
  warnings,
}: {
  pending: boolean;
  valid: boolean | undefined;
  error: string | null;
  count: number | undefined;
  warnings: string[];
}) {
  if (pending) {
    return (
      <span className="flex items-center gap-1 text-xs text-muted-foreground">
        <Loader2 className="h-3.5 w-3.5 animate-spin" /> validating…
      </span>
    );
  }
  if (valid === true && warnings.length > 0) {
    // Runs, but something in it will not do what it says (effort on an
    // agent that ignores it). The text says what; hover lists each one.
    return (
      <span
        className="flex items-center gap-1 truncate text-xs text-status-pending"
        title={warnings.join("\n")}
      >
        <TriangleAlert className="h-3.5 w-3.5 shrink-0" /> valid · {count} step
        {count === 1 ? "" : "s"} · {warnings.length} warning
        {warnings.length === 1 ? "" : "s"}
      </span>
    );
  }
  if (valid === true) {
    return (
      <span className="flex items-center gap-1 text-xs text-status-success">
        <Check className="h-3.5 w-3.5" /> valid · {count} step
        {count === 1 ? "" : "s"}
      </span>
    );
  }
  if (valid === false) {
    return (
      <span
        className="flex items-center gap-1 truncate text-xs text-destructive"
        title={error ?? ""}
      >
        <TriangleAlert className="h-3.5 w-3.5 shrink-0" /> {error ?? "invalid"}
      </span>
    );
  }
  return null;
}

/** The workflow editor screen (wrapped in its own ReactFlow provider). */
export function WorkflowEditor() {
  return (
    <ReactFlowProvider>
      <Editor />
    </ReactFlowProvider>
  );
}
