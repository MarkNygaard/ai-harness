import { useMemo } from "react";
import {
  BookOpen,
  Bot,
  CalendarClock,
  Lightbulb,
  Webhook,
  Zap,
} from "lucide-react";
import { Avatar, AvatarFallback } from "@/components/ui/avatar";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import { PersonBadge } from "@/components/PersonBadge";
import { isAutomatic, parseInitiator, sourceLabel } from "@/lib/initiator";
import {
  triggerHref,
  triggerName,
  useTriggers,
  type Trigger,
} from "@/lib/triggers";

/** The icon standing in for a person when the harness started the run. */
const SOURCE_ICON: Record<string, typeof Bot> = {
  schedule: CalendarClock,
  "linear-poller": Zap,
  webhook: Webhook,
  improvements: Lightbulb,
  facts: BookOpen,
};

/** What kind of thing started it, for the tooltip when no trigger is named. */
const SOURCE_NOUN: Record<string, string> = {
  schedule: "a schedule",
  "linear-poller": "a Linear trigger",
  webhook: "a webhook trigger",
  improvements: "the harness",
  facts: "the harness",
};

/**
 * The trigger a run's `trigger_id` names. A schedule and a run trigger live in
 * different stores, so the run's source says which one to look in. `null`
 * when the run names none, or the trigger has since been deleted (or can't be
 * listed by this viewer).
 */
export function useRunTrigger(
  source: string | null | undefined,
  triggerId: string | null | undefined,
): Trigger | null {
  const triggers = useTriggers();
  return useMemo(() => {
    if (!triggerId || !triggers.data) return null;
    const schedule = source === "schedule";
    return (
      triggers.data.find(
        (t) =>
          (schedule ? t.kind === "schedule" : t.kind !== "schedule") &&
          (t.kind === "schedule" ? t.schedule.id : t.trigger.id) === triggerId,
      ) ?? null
    );
  }, [source, triggerId, triggers.data]);
}

/**
 * Who or what started a run, in words: the person, or the trigger by name,
 * then how ("moved into a Linear column"). For the run details panel.
 */
export function useStartedByText(
  actor: string | null | undefined,
  source: string | null | undefined,
  triggerId: string | null | undefined,
): { text: string; href: string | null } {
  const trigger = useRunTrigger(source, triggerId);
  const person = parseInitiator(actor)?.label;
  const how = sourceLabel(source);
  if (person) {
    return { text: [person, how].filter(Boolean).join(" · "), href: null };
  }
  if (trigger) {
    return {
      text: [`Trigger “${triggerName(trigger)}”`, how]
        .filter(Boolean)
        .join(" · "),
      href: triggerHref(trigger),
    };
  }
  if (isAutomatic(source)) {
    const noun = SOURCE_NOUN[source ?? ""] ?? "the harness";
    const what = noun.charAt(0).toUpperCase() + noun.slice(1);
    return {
      text: [triggerId ? `${what} (since deleted)` : what, how]
        .filter(Boolean)
        .join(" · "),
      href: null,
    };
  }
  return { text: how ?? "—", href: null };
}

/**
 * Whoever or whatever started a run, as a badge.
 *
 * A person gets their initials ([`PersonBadge`]). A run nobody started — a
 * schedule, a Linear trigger, a webhook, the harness's own reviews — gets the
 * icon of what did, with the trigger's name on hover. Before, those runs
 * showed nothing at all, which read as "unknown" rather than "automatic".
 */
export function StartedBy({
  actor,
  source,
  triggerId,
  size = "default",
  className,
}: {
  actor: string | null | undefined;
  source: string | null | undefined;
  triggerId?: string | null;
  size?: "sm" | "default";
  className?: string;
}) {
  const person = parseInitiator(actor);
  if (person || !isAutomatic(source)) {
    return (
      <PersonBadge
        actor={actor}
        source={source}
        size={size}
        className={className}
      />
    );
  }
  return (
    <TriggerBadge
      source={source ?? ""}
      triggerId={triggerId ?? null}
      size={size}
      className={className}
    />
  );
}

function TriggerBadge({
  source,
  triggerId,
  size,
  className,
}: {
  source: string;
  triggerId: string | null;
  size: "sm" | "default";
  className?: string;
}) {
  const trigger = useRunTrigger(source, triggerId);
  const Icon = SOURCE_ICON[source] ?? Bot;
  const name = trigger
    ? `the trigger “${triggerName(trigger)}”`
    : (SOURCE_NOUN[source] ?? "the harness");
  const how = sourceLabel(source);
  return (
    <Tooltip>
      <TooltipTrigger
        render={
          <Avatar
            data-slot="trigger-badge"
            className={[
              size === "sm" ? "size-5" : "size-6",
              "shrink-0",
              className ?? "",
            ]
              .filter(Boolean)
              .join(" ")}
            aria-label={`Started by ${name}`}
          />
        }
      >
        <AvatarFallback className="bg-muted text-muted-foreground">
          <Icon className={size === "sm" ? "size-3" : "size-3.5"} />
        </AvatarFallback>
      </TooltipTrigger>
      <TooltipContent>
        <span className="font-medium">Started by {name}</span>
        {how && <span className="text-background/70">{how}</span>}
      </TooltipContent>
    </Tooltip>
  );
}
