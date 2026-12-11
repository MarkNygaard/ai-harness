import { useEffect, useState } from "react";
import { Link } from "react-router-dom";
import {
  IconBinaryTree2,
  IconBolt,
  IconBulb,
  IconClock,
  IconLayoutGrid,
  IconLayoutList,
  IconPlus,
} from "@tabler/icons-react";
import { LibraryDialog } from "@/components/editor/LibraryDialog";
import { PersonBadge } from "@/components/PersonBadge";
import { PublishDialog } from "@/components/editor/PublishDialog";
import { RecentlyDeleted } from "@/components/editor/RecentlyDeleted";
import { SettingsShell } from "@/components/SettingsShell";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent } from "@/components/ui/card";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { useWorkflowList } from "@/lib/authoring";
import { reflowParagraphs } from "@/lib/prose";
import { titleFromSlug } from "@/lib/workflow-name";
import {
  UNUSED_AFTER_DAYS,
  isUnused,
  sortWorkflows,
  starterGroups,
  usageText,
  type WorkflowSort,
} from "@/lib/workflow-usage";
import type { WorkflowStarter, WorkflowSummary } from "@/types/authoring";

type View = "grid" | "list";

const SORTS: Record<WorkflowSort, string> = {
  name: "By name",
  recent: "Latest run first",
  stale: "Longest idle first",
};

/** Personal, per-browser layout choice for this page. */
const VIEW_KEY = "harness.workflows.view";

function loadView(): View {
  try {
    return localStorage.getItem(VIEW_KEY) === "list" ? "list" : "grid";
  } catch {
    return "grid";
  }
}

/** Browse bundled + project workflows; click to edit, or create a new one. */
export function WorkflowsList() {
  const workflows = useWorkflowList();
  const [view, setView] = useState<View>(loadView);
  const [sort, setSort] = useState<WorkflowSort>("name");
  const [unusedOnly, setUnusedOnly] = useState(false);

  useEffect(() => {
    try {
      localStorage.setItem(VIEW_KEY, view);
    } catch {
      /* private mode / storage disabled — the choice just won't persist */
    }
  }, [view]);

  // The API already resolves shadowing (a project workflow hides the bundled
  // default of the same name), so a name appears in exactly one group.
  //
  // "Custom", not "Yours": the harness is a shared instance, so a project
  // workflow was as likely authored by a teammate as by whoever is looking.
  const all = workflows.data ?? [];
  const now = Date.now();
  // Absent on every row when the server has no run history: then there is
  // nothing to sort or filter by, and the controls stay away.
  const hasUsage = all.some((wf) => wf.usage);
  const unused = all.filter((wf) => isUnused(wf, now));
  const shown = sortWorkflows(unusedOnly ? unused : all, sort);
  // Three groups, not two. An installed workflow is written to
  // `.harness/workflows/` like any other, so it arrives as `project` and would
  // otherwise be indistinguishable from something written here — which loses
  // the whole distinction the library exists to make the moment you close its
  // dialog. `installed` is the local record, so this grouping is right even
  // with the registry unreachable.
  // Publishing also writes an `installed` row — the row is the link between a
  // local file and a registry slug, and publishing creates exactly that link.
  // It still belongs under Custom: you wrote it, you can edit it, and the
  // update flows the other way. Only the `published` flag separates the two.
  const mine = (wf: WorkflowSummary) => wf.installed?.published === true;
  const installed = shown.filter(
    (wf) => wf.source === "project" && wf.installed && !mine(wf),
  );
  const custom = shown.filter(
    (wf) => wf.source === "project" && (!wf.installed || mine(wf)),
  );
  const templates = shown.filter((wf) => wf.source === "bundled");

  return (
    <SettingsShell
      title="Workflows"
      viewActions={
        <>
          <ViewToggle view={view} onChange={setView} />
          <LibraryDialog />
          <Button size="sm" render={<Link to="/settings/workflows/new" />}>
            <IconPlus className="size-4" />
            New workflow
          </Button>
        </>
      }
    >
      <div className="mx-auto flex max-w-7xl flex-col gap-6 p-6">
        <div className="sm:pr-64">
          <h1 className="flex items-center gap-2 text-lg font-semibold">
            <IconBinaryTree2 className="size-5 text-accent-orange" />
            Workflows
          </h1>
          <p className="mt-1 text-sm text-muted-foreground">
            Edit a workflow in the visual builder. Editing a built-in one never
            changes the original: saving makes a copy that shadows it, and that
            copy stops picking up future improvements until you reset it. The
            library has more.
          </p>
        </div>

        {hasUsage && (
          <div className="flex flex-wrap items-center gap-2">
            <Select
              value={sort}
              onValueChange={(v) => v != null && setSort(v as WorkflowSort)}
            >
              <SelectTrigger size="sm" aria-label="Order">
                <SelectValue>{(v: WorkflowSort) => SORTS[v]}</SelectValue>
              </SelectTrigger>
              <SelectContent>
                {Object.entries(SORTS).map(([value, label]) => (
                  <SelectItem key={value} value={value}>
                    {label}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
            <Button
              size="sm"
              variant={unusedOnly ? "secondary" : "outline"}
              aria-pressed={unusedOnly}
              disabled={unused.length === 0 && !unusedOnly}
              onClick={() => setUnusedOnly((on) => !on)}
            >
              Unused
              <span className="tabular-nums text-muted-foreground">
                {unused.length}
              </span>
            </Button>
            {unusedOnly && (
              <p className="text-xs text-muted-foreground">
                {unused.length === 0 ? "None. " : ""}
                Unused: no run in {UNUSED_AFTER_DAYS} days, and no trigger,
                schedule or Linear binding that is switched on starts it. A
                deleted workflow can be restored from Recently deleted.
              </p>
            )}
          </div>
        )}

        {workflows.isLoading && (
          <p className="text-sm text-muted-foreground">Loading…</p>
        )}
        {workflows.isError && (
          <p className="text-sm text-destructive">
            Failed to load workflows: {workflows.error.message}
          </p>
        )}
        {!workflows.isLoading && all.length === 0 && (
          <p className="text-sm text-muted-foreground">No workflows yet.</p>
        )}

        <Section
          title="Custom"
          count={custom.length}
          note="written here"
          view={view}
        >
          {custom.map((wf) => (
            <WorkflowCard
              key={wf.name}
              wf={wf}
              view={view}
              now={now}
              publishable
            />
          ))}
        </Section>
        {custom.length === 0 && all.length > 0 && !unusedOnly && (
          <p className="-mt-4 text-xs text-muted-foreground">
            None yet. Saving a built-in one below creates an editable copy here,
            or install one from the library.
          </p>
        )}

        <Section
          title="Installed"
          count={installed.length}
          note="from the library"
          view={view}
        >
          {installed.map((wf) => (
            <WorkflowCard key={wf.name} wf={wf} view={view} now={now} />
          ))}
        </Section>

        <Section
          title="Built in"
          count={templates.length}
          note="ships with the harness"
          view={view}
        >
          {templates.map((wf) => (
            <WorkflowCard key={wf.name} wf={wf} view={view} now={now} />
          ))}
        </Section>

        <RecentlyDeleted />
      </div>
    </SettingsShell>
  );
}

/** Grid/list switch. Icon-only — the two layouts are self-evident. */
function ViewToggle({
  view,
  onChange,
}: {
  view: View;
  onChange: (v: View) => void;
}) {
  const options: { value: View; label: string; Icon: typeof IconLayoutGrid }[] =
    [
      { value: "grid", label: "Grid view", Icon: IconLayoutGrid },
      { value: "list", label: "List view", Icon: IconLayoutList },
    ];
  return (
    <div
      className="flex items-center rounded-md border border-border p-0.5"
      role="group"
      aria-label="Layout"
    >
      {options.map(({ value, label, Icon }) => (
        <Button
          key={value}
          variant={view === value ? "secondary" : "ghost"}
          size="icon-sm"
          title={label}
          aria-label={label}
          aria-pressed={view === value}
          onClick={() => onChange(value)}
        >
          <Icon className="size-4" />
        </Button>
      ))}
    </div>
  );
}

/** A titled group. Renders nothing when empty so the page stays quiet. */
function Section({
  title,
  count,
  note,
  view,
  children,
}: {
  title: string;
  count: number;
  note?: string;
  view: View;
  children: React.ReactNode;
}) {
  if (count === 0) return null;
  return (
    <section className="flex flex-col gap-2">
      <div className="flex items-center gap-2">
        <h2 className="text-xs font-semibold uppercase tracking-wide text-muted-foreground">
          {title}
        </h2>
        {note && (
          <span className="text-[11px] text-muted-foreground">{note}</span>
        )}
        <span className="ml-auto text-[11px] tabular-nums text-muted-foreground">
          {count}
        </span>
      </div>
      <div
        className={
          view === "grid"
            ? "grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4"
            : "flex flex-col gap-2"
        }
      >
        {children}
      </div>
    </section>
  );
}

/**
 * This workflow is standing in front of a built-in one.
 *
 * Saving an edit to a built-in writes a project file at the same name, and the
 * built-in then disappears from the listing entirely — so without this an
 * override reads as an ordinary custom workflow, and the fact that runs of that
 * name no longer use the shipped version is invisible. Opening it offers
 * "Reset to default".
 */
function OverrideBadge() {
  return (
    <span
      className="shrink-0 rounded-sm bg-muted px-1.5 py-0.5 text-[10px] font-medium text-muted-foreground"
      title="Replaces the built-in workflow of this name. Open it and choose Reset to default to go back."
    >
      overrides built-in
    </span>
  );
}

/**
 * This workflow has improvement suggestions switched on (`improvements:`).
 *
 * Without it there was no way to tell from the UI which workflows review their
 * own runs — the setting lived only in the YAML.
 */
function ImprovementsBadge({ every }: { every: number }) {
  return (
    <span
      className="inline-flex shrink-0 items-center gap-1 rounded-sm bg-muted px-1.5 py-0.5 text-[10px] font-medium text-muted-foreground"
      title={`Improvement suggestions are on: the harness reviews every ${every} finished runs per project and suggests changes`}
    >
      <IconBulb className="size-3" />
      improves every {every}
    </span>
  );
}

/**
 * Who wrote this workflow, as one or two circles.
 *
 * The last editor only appears when they are not the creator — on a workflow
 * one person made and keeps tending, two identical circles would be noise. When
 * they differ, that is the fact worth showing.
 */
function Authors({ wf }: { wf: WorkflowSummary }) {
  const a = wf.authorship;
  if (!a) return null;
  const sameHand = a.updated_actor === a.created_actor;
  return (
    <div className="flex shrink-0 items-center -space-x-1">
      <PersonBadge
        actor={a.created_actor}
        source={a.created_source}
        action="Created by"
        size="sm"
        className="ring-1 ring-background"
      />
      {!sameHand && (
        <PersonBadge
          actor={a.updated_actor}
          source={a.updated_source}
          action="Last edited by"
          size="sm"
          className="ring-1 ring-background"
        />
      )}
    </div>
  );
}

const STARTER_ICON: Record<WorkflowStarter["kind"], typeof IconBolt> = {
  trigger: IconBolt,
  schedule: IconClock,
  linear: IconBolt,
  workflow: IconBinaryTree2,
};

/**
 * When the workflow last ran and what is set up to start it: the two things
 * that say whether anyone would miss it.
 */
function Usage({ wf, now }: { wf: WorkflowSummary; now: number }) {
  if (!wf.usage) return null;
  const last = wf.usage.last_run_at
    ? `Last run ${new Date(wf.usage.last_run_at).toLocaleString()}` +
      (wf.usage.last_status ? `, ${wf.usage.last_status}` : "") +
      `. ${wf.usage.runs} in all.`
    : undefined;
  return (
    <div className="flex flex-wrap items-center gap-1.5 text-[11px] text-muted-foreground">
      <span className="tabular-nums" title={last}>
        {usageText(wf.usage, now)}
      </span>
      {isUnused(wf, now) && (
        <Badge
          variant="outline"
          title={`No run in ${UNUSED_AFTER_DAYS} days, and nothing switched on starts it`}
        >
          unused
        </Badge>
      )}
      {starterGroups(wf.starters ?? []).map((g) => {
        const Icon = STARTER_ICON[g.kind];
        return (
          <Badge
            key={g.kind}
            variant="secondary"
            className={g.enabled ? undefined : "opacity-60"}
            title={
              (g.kind === "workflow"
                ? "Started from the report of:\n"
                : "Started by:\n") + g.detail
            }
          >
            <Icon />
            {g.label}
            {!g.enabled && " (off)"}
          </Badge>
        );
      })}
    </div>
  );
}

function WorkflowCard({
  wf,
  view,
  now,
  publishable = false,
}: {
  wf: WorkflowSummary;
  view: View;
  now: number;
  /** Offer Publish. Only for workflows written here — a built-in cannot be
   *  published, and an installed one is somebody else's to update. */
  publishable?: boolean;
}) {
  const steps = `${wf.node_count} step${wf.node_count === 1 ? "" : "s"}`;
  // Readable heading, canonical slug kept alongside: the slug is what you type
  // in YAML, pass to MCP and bind Linear triggers to, so hiding it would cost
  // more than the prettier title gains.
  // An installed workflow keeps the title its publisher gave it. A slug cannot
  // always carry one: "GEO Audit - Ecommerce" installs as `geo-audit`, and
  // deriving the heading from that stem drops the half saying which audit it
  // is — so the card disagreed with the library dialog it was installed from.
  // Only for installed rows: `titleFromSlug` round-trips to the slug exactly
  // (see `lib/workflow-name`), and that invariant is what makes it safe as a
  // stand-in elsewhere. A publisher's title does not round-trip, which is fine
  // here only because the canonical name is shown in mono directly below it.
  const title = wf.installed?.title || titleFromSlug(wf.name);
  const description = wf.description ? reflowParagraphs(wf.description) : "";

  return (
    // Relative wrapper so Publish can sit over the card without being inside
    // the Link — a button nested in an anchor opens the dialog *and*
    // navigates away from it.
    <div className="group relative">
      <Link
        to={`/settings/workflows/${encodeURIComponent(wf.name)}`}
        className="block"
        title={description || title}
      >
        <Card className="h-full transition-colors group-hover:border-accent-orange/50">
          {view === "grid" ? (
            // A fixed height rather than an aspect ratio: the height is then the
            // same at every breakpoint, so the description's line clamp below can
            // be a single value that actually matches the box. (With a ratio, the
            // card's height changed with the column count and no one clamp could
            // reach the footer at every width.)
            // Wide side margins, shallow top and bottom: the generous `px` narrows
            // the text column so lines are short enough to read comfortably, while
            // the modest `py` spends the fixed height on content rather than air.
            <CardContent className="flex h-40 flex-col gap-3 px-7 py-3 sm:h-72">
              <div className="min-w-0">
                <span className="line-clamp-2 text-sm font-medium leading-snug">
                  {title}
                </span>
                <span className="mt-0.5 block truncate font-mono text-[10px] text-muted-foreground">
                  {wf.name}
                </span>
              </div>
              {/* Reflowed first (see `reflowParagraphs`) so paragraphs wrap to the
                card's width instead of to the YAML's, then `whitespace-pre-line`
                keeps the blank lines between them.
                Deliberately NOT `flex-1`: that sized the box from the flex
                container while the clamp sized it from the line count, and the
                overflow clipped the disagreement — a sliced part-line instead of
                a clean ellipsis. Letting the clamp own the height means the box is
                always a whole number of lines; the card's fixed height has room
                for six above a usage line that has wrapped onto a second row,
                and `mt-auto` below pins the footer. */}
              <p className="line-clamp-3 whitespace-pre-line text-xs leading-5 text-muted-foreground sm:line-clamp-6">
                {description}
              </p>
              <div className="mt-auto">
                <Usage wf={wf} now={now} />
              </div>
              <div className="flex items-center gap-2 text-[11px] tabular-nums text-muted-foreground">
                <span>{steps}</span>
                {wf.overrides_bundled && <OverrideBadge />}
                {wf.improvements?.every ? (
                  <ImprovementsBadge every={wf.improvements.every} />
                ) : null}
                <Authors wf={wf} />
              </div>
            </CardContent>
          ) : (
            <CardContent className="flex items-center gap-3 py-3">
              <IconBinaryTree2 className="size-5 shrink-0 text-accent-orange" />
              <div className="min-w-0 flex-1">
                <div className="flex min-w-0 items-baseline gap-2">
                  <span className="truncate text-sm font-medium">{title}</span>
                  <span className="shrink-0 font-mono text-[10px] text-muted-foreground">
                    {wf.name}
                  </span>
                </div>
                {description && (
                  // No `whitespace-pre-line` here: at two lines a paragraph break
                  // would spend one of them, so the reflowed text runs on instead.
                  <p className="mt-0.5 line-clamp-2 text-xs text-muted-foreground">
                    {description}
                  </p>
                )}
                <div className="mt-1">
                  <Usage wf={wf} now={now} />
                </div>
              </div>
              {wf.overrides_bundled && <OverrideBadge />}
              {wf.improvements?.every ? (
                <ImprovementsBadge every={wf.improvements.every} />
              ) : null}
              <Authors wf={wf} />
              <div className="shrink-0 text-right text-[11px] tabular-nums text-muted-foreground">
                {steps}
              </div>
            </CardContent>
          )}
        </Card>
      </Link>
      {publishable && (
        <div className="absolute right-2 top-2 opacity-0 transition-opacity focus-within:opacity-100 group-hover:opacity-100">
          <PublishDialog wf={wf} />
        </div>
      )}
    </div>
  );
}
