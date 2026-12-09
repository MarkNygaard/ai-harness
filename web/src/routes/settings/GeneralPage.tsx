import { useEffect, useState } from "react";
import { SettingsShell } from "@/components/SettingsShell";
import { Button } from "@/components/ui/button";
import { Card, CardContent } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Link } from "react-router-dom";
import { Badge } from "@/components/ui/badge";
import {
  type StepConfinement,
  useGeneralSettings,
  useSetGeneralSettings,
} from "@/lib/settings";
import {
  type TriggerSystem,
  useSetTriggerSystem,
  useTriggerSystem,
} from "@/lib/triggers";

export function GeneralPage() {
  const settings = useGeneralSettings(true);
  const save = useSetGeneralSettings();
  const [value, setValue] = useState("");
  const [touched, setTouched] = useState(false);
  const [runs, setRuns] = useState("");
  const [runsTouched, setRunsTouched] = useState(false);

  const data = settings.data;
  const concurrency = data?.concurrency;
  // Seed the field once, then leave the operator's typing alone.
  useEffect(() => {
    if (data && !touched) setValue(data.public_url ?? "");
  }, [data, touched]);
  useEffect(() => {
    if (concurrency && !runsTouched) setRuns(concurrency.stored ?? "");
  }, [concurrency, runsTouched]);

  const inherited = !data?.stored && !!data?.from_environment;
  const runsInherited = !concurrency?.stored && !!concurrency?.from_environment;

  return (
    <SettingsShell title="General">
      <div className="mx-auto flex max-w-3xl flex-col gap-5 p-6">
        <section className="flex flex-col gap-2">
          <h2 className="text-xs font-semibold uppercase tracking-wide text-muted-foreground">
            Domain
          </h2>
          <Card>
            <CardContent className="flex flex-col gap-3 px-4 py-3.5">
              <div>
                <div className="text-[13px] font-medium">Public URL</div>
                <div className="text-[11px] text-muted-foreground">
                  The address this harness tells the outside world to use. It
                  builds the Linear callback and webhook URLs, the MCP endpoint,
                  and every run link.
                </div>
              </div>

              <form
                className="flex flex-col gap-2 sm:flex-row sm:items-center"
                onSubmit={(e) => {
                  e.preventDefault();
                  save.mutate({ public_url: value.trim() || null });
                }}
              >
                <input
                  value={value}
                  onChange={(e) => {
                    setValue(e.target.value);
                    setTouched(true);
                  }}
                  placeholder="https://harness.example.com"
                  aria-label="Public URL"
                  className="h-8 min-w-0 flex-1 rounded-md border border-input bg-transparent px-2 font-mono text-[12px] outline-none focus:ring-2 focus:ring-ring"
                />
                <Button type="submit" size="sm" disabled={save.isPending}>
                  {save.isPending ? "Saving…" : "Save"}
                </Button>
                {data?.stored && (
                  <Button
                    type="button"
                    size="sm"
                    variant="ghost"
                    disabled={save.isPending}
                    title="Go back to the value from the environment"
                    onClick={() => {
                      setTouched(false);
                      save.mutate({ public_url: null });
                    }}
                  >
                    Clear
                  </Button>
                )}
              </form>

              {inherited && (
                <span className="text-[11px] text-muted-foreground">
                  Currently inherited from{" "}
                  <code className="font-mono">HARNESS_PUBLIC_URL</code>. Saving
                  here overrides it without a redeploy.
                </span>
              )}
              {!data?.public_url && !settings.isLoading && (
                <span className="text-[11px] text-destructive">
                  Not set. Connecting Linear and connecting an editor both need
                  an address to hand out.
                </span>
              )}
              {save.isError && (
                <span className="text-[11px] text-destructive">
                  {save.error.message}
                </span>
              )}
              {settings.isError && (
                <span className="text-[11px] text-destructive">
                  {settings.error.message}
                </span>
              )}
            </CardContent>
          </Card>

          <p className="text-[11px] text-muted-foreground">
            This only sets the address the harness advertises. It does not
            provision DNS or a certificate — those stay with your ingress or
            tunnel.
          </p>
        </section>

        <section className="flex flex-col gap-2">
          <h2 className="text-xs font-semibold uppercase tracking-wide text-muted-foreground">
            Capacity
          </h2>
          <Card>
            <CardContent className="flex flex-col gap-3 px-4 py-3.5">
              <div>
                <div className="text-[13px] font-medium">
                  Runs at the same time
                </div>
                <div className="text-[11px] text-muted-foreground">
                  How many runs this harness executes at once, across every
                  project and every way a run can start. A run is close to idle
                  while it waits on a model, then spikes hard through dependency
                  install, build and tests — so the right number is about how
                  many of those spikes the host can take together, not how many
                  runs you want.
                </div>
              </div>

              <form
                className="flex flex-col gap-2 sm:flex-row sm:items-center"
                onSubmit={(e) => {
                  e.preventDefault();
                  const n = Number.parseInt(runs, 10);
                  save.mutate({
                    max_concurrent_runs: Number.isFinite(n) ? n : null,
                  });
                }}
              >
                <Input
                  value={runs}
                  onChange={(e) => {
                    setRuns(e.target.value);
                    setRunsTouched(true);
                  }}
                  type="number"
                  min={1}
                  inputMode="numeric"
                  placeholder={String(concurrency?.effective ?? 2)}
                  aria-label="Runs at the same time"
                  className="w-24 font-mono text-[12px]"
                />
                <Button type="submit" size="sm" disabled={save.isPending}>
                  {save.isPending ? "Saving…" : "Save"}
                </Button>
                {concurrency?.stored && (
                  <Button
                    type="button"
                    size="sm"
                    variant="ghost"
                    disabled={save.isPending}
                    title="Go back to the environment value, or the default"
                    onClick={() => {
                      setRunsTouched(false);
                      save.mutate({ max_concurrent_runs: null });
                    }}
                  >
                    Clear
                  </Button>
                )}
              </form>

              <span className="text-[11px] text-muted-foreground">
                Currently {concurrency?.effective ?? "—"}
                {runsInherited && (
                  <>
                    , inherited from{" "}
                    <code className="font-mono">
                      HARNESS_MAX_CONCURRENT_RUNS
                    </code>
                  </>
                )}
                {!concurrency?.stored && !concurrency?.from_environment && (
                  <> — the built-in default</>
                )}
                {!!concurrency?.host_parallelism && (
                  <> · this host reports {concurrency.host_parallelism} cores</>
                )}
                .
              </span>
            </CardContent>
          </Card>

          <p className="text-[11px] text-muted-foreground">
            Cores are what the host advertises, not what a container limit
            allows — under <code className="font-mono">--cpus</code> the count
            above is still the whole machine.
          </p>
        </section>

        <TriggerSystemSection />

        {data?.step_confinement && (
          <ConfinementSection status={data.step_confinement} />
        )}
      </div>
    </SettingsShell>
  );
}

const SYSTEMS: { value: TriggerSystem; title: string; body: string }[] = [
  {
    value: "classic",
    title: "Project bindings (classic)",
    body: "Each project's Linear tab maps a team to a workflow and also moves the issue through In Progress, Review and Ready.",
  },
  {
    value: "triggers",
    title: "Triggers page",
    body: "Linear triggers on the Triggers page only start the run. The workflow moves the issue with its own linear: steps.",
  },
];

/**
 * Which system starts Linear runs. One switch for the whole harness, because
 * both read the same issues: running the two at once would start every issue
 * twice. Webhooks and schedules work under either.
 */
function TriggerSystemSection() {
  const system = useTriggerSystem();
  const set = useSetTriggerSystem();
  return (
    <section className="flex flex-col gap-2">
      <h2 className="text-xs font-semibold uppercase tracking-wide text-muted-foreground">
        Linear triggers
      </h2>
      <Card>
        <CardContent className="flex flex-col gap-3 px-4 py-3.5">
          <div className="text-[11px] text-muted-foreground">
            Which of the two starts runs from Linear issues. The other is kept
            but idle, so switching back loses nothing. Set up the{" "}
            <Link className="underline" to="/triggers?kind=linear">
              Linear triggers
            </Link>{" "}
            you need before switching to them, and add{" "}
            <code className="font-mono">linear:</code> steps to the workflows
            that should move their issue.
          </div>
          <div className="grid gap-2 sm:grid-cols-2">
            {SYSTEMS.map((s) => {
              const active = system.data === s.value;
              return (
                <button
                  key={s.value}
                  type="button"
                  aria-pressed={active}
                  disabled={set.isPending || !system.data}
                  onClick={() => !active && set.mutate(s.value)}
                  className={
                    "flex flex-col gap-1 rounded-lg border p-3 text-left transition-colors outline-none focus-visible:ring-3 focus-visible:ring-ring/50 disabled:opacity-60 " +
                    (active
                      ? "border-primary bg-primary/5"
                      : "border-border hover:bg-muted/50")
                  }
                >
                  <span className="text-[13px] font-medium">
                    {s.title}
                    {active && (
                      <span className="ml-2 text-[11px] font-normal text-muted-foreground">
                        in use
                      </span>
                    )}
                  </span>
                  <span className="text-[11px] text-muted-foreground">
                    {s.body}
                  </span>
                </button>
              );
            })}
          </div>
          {set.isError && (
            <p className="text-[11px] text-destructive">{set.error.message}</p>
          )}
        </CardContent>
      </Card>
    </section>
  );
}

/**
 * Whether steps run confined, read-only: it is set by the server's
 * environment and the kernel, not here.
 */
function ConfinementSection({ status }: { status: StepConfinement }) {
  const required = status.mode === "require";
  return (
    <section className="flex flex-col gap-2">
      <h2 className="text-xs font-semibold uppercase tracking-wide text-muted-foreground">
        Step isolation
      </h2>
      <Card>
        <CardContent className="flex flex-col gap-2 px-4 py-3.5">
          <div className="flex flex-wrap items-center gap-2">
            <span className="text-[13px] font-medium">
              Filesystem confinement
            </span>
            {status.enforced ? (
              <Badge variant="success">
                {required ? "Required and enforced" : "Enforced"}
              </Badge>
            ) : (
              <Badge variant="destructive">
                {required ? "Required, unavailable" : "Not enforced"}
              </Badge>
            )}
          </div>
          <div className="text-[11px] text-muted-foreground">
            {status.enforced ? (
              <>
                Every step, agents and scripts alike, can write only to its
                workspace, temp, the shared caches and the agents&apos; own
                state (Landlock v{status.landlock_abi}).
              </>
            ) : (
              <>Steps can write anywhere the server can: {status.problem}.</>
            )}{" "}
            Set by <code className="font-mono">HARNESS_FS_SANDBOX</code> in the
            server&apos;s environment: <code className="font-mono">off</code>{" "}
            turns it off, and <code className="font-mono">require</code> keeps
            the server from starting where steps can&apos;t be confined.
          </div>
        </CardContent>
      </Card>
    </section>
  );
}
