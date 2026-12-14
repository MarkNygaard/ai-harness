import { RUN_STATUS_VARIANT } from "@/components/runflow/format";
import { useMemo, useState } from "react";
import { Link, useParams, useNavigate } from "react-router-dom";
import { ReactFlowProvider } from "@xyflow/react";
import { Info, ListX } from "lucide-react";
import { AppShell } from "@/components/AppShell";
import { StartedBy, useStartedByText } from "@/components/StartedBy";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Separator } from "@/components/ui/separator";
import {
  Sheet,
  SheetContent,
  SheetHeader,
  SheetTitle,
  SheetTrigger,
} from "@/components/ui/sheet";
import { Markdown } from "@/components/Markdown";
import { RunFlow } from "@/components/runflow/RunFlow";
import { TaskOverview } from "@/components/runflow/TaskOverview";
import { WorkflowReport } from "@/components/report/WorkflowReport";
import { RunScreenshots } from "@/components/runs/RunScreenshots";
import { useCancelRun, useRerunRun, useRunView } from "@/lib/runs";
import { useRunScreenshots } from "@/lib/screenshots";
import { parseWorkflowVerdict, useWorkflowUi } from "@/lib/report";
type Panel = "graph" | "overview" | "report" | "screenshots";

export function RunDetailPage() {
  const { id = null } = useParams();
  const run = useRunView(id);
  const navigate = useNavigate();
  const [panel, setPanel] = useState<Panel>("graph");
  const cancel = useCancelRun();
  const rerun = useRerunRun();
  // A workflow that declares `ui.report` gets a report tab, rendered from its
  // verdict node's JSON output.
  const declaredReport = useWorkflowUi(run.workflow)?.report ?? null;
  const report = useMemo(
    () =>
      declaredReport
        ? parseWorkflowVerdict(run.nodes, declaredReport.verdict_node)
        : null,
    [run.nodes, declaredReport],
  );

  // Kept as the run ends, so the tab appears once there is something to show,
  // or something that was shown and has since expired.
  const shots = useRunScreenshots(id, run.live).data;
  const startedBy = useStartedByText(
    run.triggerActor,
    run.triggerSource,
    run.triggerId,
  );
  const hasShots =
    !!shots && (shots.screenshots.length > 0 || shots.expired != null);

  const done = run.nodes.filter((n) =>
    ["success", "failed", "skipped", "cancelled"].includes(n.status),
  ).length;

  return (
    <AppShell title={run.title ?? run.workflow ?? id ?? "run"}>
      <div className="flex h-full flex-col">
        <div className="flex flex-none items-center gap-3 border-b border-border px-6 py-3">
          <Badge variant={RUN_STATUS_VARIANT[run.status] ?? "default"}>
            {run.status}
          </Badge>
          <StartedBy
            actor={run.triggerActor}
            source={run.triggerSource}
            triggerId={run.triggerId}
          />
          {run.live && (
            <span className="flex items-center gap-1.5 text-xs text-status-running">
              <span className="h-1.5 w-1.5 animate-pulse rounded-full bg-status-running" />
              Live
            </span>
          )}
          {/* The title is in the header bar above, which is this page's one
              place for it. This line carries only what that bar cannot: which
              workflow ran, and the run's own id. */}
          <div
            className="min-w-0 truncate font-mono text-[11px] text-muted-foreground"
            title={run.title ?? undefined}
          >
            {run.title && run.workflow ? `${run.workflow} · ` : ""}
            {id}
          </div>
          <div className="ml-auto text-xs text-muted-foreground">
            {done}/{run.nodes.length} steps
          </div>
          {run.live && id && (
            <Button
              variant="outline"
              size="sm"
              disabled={cancel.isPending}
              onClick={() => cancel.mutate(id)}
            >
              {cancel.isPending ? "Stopping…" : "Stop"}
            </Button>
          )}
          {/* A queued run has nothing to stop yet; cancelling it takes it out
              of the queue before it starts. */}
          {run.status === "queued" && id && (
            <Button
              variant="outline"
              size="sm"
              disabled={cancel.isPending}
              title="Take this run out of the queue before it starts"
              onClick={() => cancel.mutate(id)}
            >
              <ListX className="size-3.5" />
              {cancel.isPending ? "Removing…" : "Remove from queue"}
            </Button>
          )}
          {!run.live && run.status !== "queued" && id && (
            <Button
              variant="outline"
              size="sm"
              disabled={rerun.isPending}
              title="Start a fresh run of this workflow with the same inputs"
              onClick={() =>
                rerun.mutate(id, {
                  onSuccess: (res) => navigate(`/runs/${res.run_id}`),
                })
              }
            >
              {rerun.isPending ? "Starting…" : "Rerun"}
            </Button>
          )}
          <Sheet>
            <SheetTrigger
              render={
                <Button variant="outline" size="sm">
                  <Info className="size-3.5" />
                  Details
                </Button>
              }
            />
            <SheetContent className="flex flex-col gap-0 p-0">
              <SheetHeader>
                <SheetTitle>Run details</SheetTitle>
              </SheetHeader>
              <Separator />
              <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-2 p-4 text-sm">
                <Field label="Project" value={run.project ?? "—"} />
                <Field label="Workflow" value={run.workflow ?? "—"} />
                <Field label="Run ID" value={id ?? "—"} mono />
                <Field label="Status" value={run.status} />
                <Field
                  label="Recorded"
                  value={
                    run.recordedAt
                      ? new Date(run.recordedAt).toLocaleString()
                      : "—"
                  }
                />
                {/* Spelled out here rather than left to the header's circle:
                    initials identify nobody on their own, and this panel is
                    where someone comes to find out. */}
                {Object.entries(run.inputs ?? {}).map(([name, value]) => (
                  <Field key={name} label={name} value={value} mono />
                ))}
                <dt className="text-muted-foreground">Started by</dt>
                <dd className="truncate">
                  {startedBy.href ? (
                    <Link
                      to={startedBy.href}
                      className="underline-offset-2 hover:underline"
                    >
                      {startedBy.text}
                    </Link>
                  ) : (
                    startedBy.text
                  )}
                </dd>
              </dl>
              <Separator />
              <div className="min-h-0 flex-1 overflow-y-auto p-4">
                <div className="mb-1 text-xs font-medium text-muted-foreground">
                  Description
                </div>
                {run.description ? (
                  <Markdown>{run.description}</Markdown>
                ) : (
                  <p className="text-sm italic text-muted-foreground">
                    No description
                  </p>
                )}
              </div>
            </SheetContent>
          </Sheet>
          <div className="flex overflow-hidden rounded-md border border-border text-xs">
            <PanelTab
              label="Graph"
              active={panel === "graph"}
              onClick={() => setPanel("graph")}
            />
            <PanelTab
              label="Overview"
              active={panel === "overview"}
              onClick={() => setPanel("overview")}
            />
            {report && declaredReport && (
              <PanelTab
                label={declaredReport.label}
                active={panel === "report"}
                onClick={() => setPanel("report")}
              />
            )}
            {hasShots && (
              <PanelTab
                label="Screenshots"
                active={panel === "screenshots"}
                onClick={() => setPanel("screenshots")}
              />
            )}
          </div>
        </div>

        <div className="min-h-0 flex-1">
          {panel === "graph" ? (
            // Keyed by run: this route re-renders rather than remounting when
            // you move between runs, and without a key the next run inherits
            // the previous one's viewport — including the fact that somebody
            // had panned it.
            <ReactFlowProvider key={id ?? "none"}>
              <RunFlow nodes={run.nodes} />
            </ReactFlowProvider>
          ) : panel === "screenshots" && id && shots && hasShots ? (
            <div className="h-full overflow-y-auto p-6">
              <RunScreenshots runId={id} data={shots} />
            </div>
          ) : panel === "report" && report && declaredReport ? (
            <div className="h-full overflow-y-auto p-6">
              <WorkflowReport
                verdict={report}
                scored={declaredReport.scored}
                project={run.project}
                runId={id}
                workflow={run.workflow}
                verdictNode={declaredReport.verdict_node}
                actions={declaredReport.actions ?? []}
                status={declaredReport.status ?? "none"}
                layout={declaredReport.layout ?? "list"}
                apply={declaredReport.apply ?? null}
                runTitle={run.title ?? null}
              />
            </div>
          ) : (
            <div className="h-full overflow-y-auto p-6">
              <TaskOverview nodes={run.nodes} />
            </div>
          )}
        </div>
      </div>
    </AppShell>
  );
}

function PanelTab({
  label,
  active,
  onClick,
}: {
  label: string;
  active: boolean;
  onClick: () => void;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      className={
        active
          ? "bg-secondary px-3 py-1 font-medium text-secondary-foreground"
          : "px-3 py-1 text-muted-foreground hover:bg-secondary/50"
      }
    >
      {label}
    </button>
  );
}

function Field({
  label,
  value,
  mono,
}: {
  label: string;
  value: string;
  mono?: boolean;
}) {
  return (
    <>
      <dt className="text-muted-foreground">{label}</dt>
      <dd className={mono ? "truncate font-mono text-xs" : "truncate"}>
        {value}
      </dd>
    </>
  );
}
