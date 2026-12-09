/**
 * A workflow's declared inputs on the client: the start form's initial
 * values, and what a form sends. The server checks every value again, so
 * this only shapes them; it never decides what's valid.
 */
import { useEffect, useState } from "react";
import { useWorkflowList } from "@/lib/authoring";
import type { WorkflowInputSpec } from "@/types/authoring";

export type InputSpecs = Record<string, WorkflowInputSpec>;

/** Each input's value as the form edits it: text, its default or empty. */
export function initialInputValues(
  specs: InputSpecs | undefined,
  saved?: Record<string, unknown> | null,
): Record<string, string> {
  const out: Record<string, string> = {};
  for (const [name, spec] of Object.entries(specs ?? {})) {
    const given = saved?.[name];
    out[name] =
      given === undefined || given === null
        ? (spec.default ?? "")
        : String(given);
  }
  return out;
}

/**
 * What a form sends for the inputs: only the ones that have a value, each in
 * its declared type where it parses as one. Left as text otherwise, so the
 * server says what's wrong. `templates` keeps a `{{…}}` value as text (a
 * webhook fills it in per delivery).
 */
export function inputsToSend(
  specs: InputSpecs | undefined,
  values: Record<string, string>,
  templates = false,
): Record<string, string | number | boolean> {
  const out: Record<string, string | number | boolean> = {};
  for (const [name, spec] of Object.entries(specs ?? {})) {
    const raw = (values[name] ?? "").trim();
    if (raw === "") continue;
    if (templates && raw.includes("{{")) {
      out[name] = raw;
      continue;
    }
    if (spec.type === "integer" || spec.type === "number") {
      const n = Number(raw);
      out[name] = Number.isFinite(n) ? n : raw;
    } else if (spec.type === "boolean") {
      out[name] = raw === "true" ? true : raw === "false" ? false : raw;
    } else {
      out[name] = raw;
    }
  }
  return out;
}

/** Names of required inputs that have no value yet. */
export function missingRequired(
  specs: InputSpecs | undefined,
  values: Record<string, string>,
): string[] {
  return Object.entries(specs ?? {})
    .filter(([name, spec]) => spec.required && !(values[name] ?? "").trim())
    .map(([name]) => name);
}

/**
 * A form's inputs for `workflow`: its declared inputs, their values (the
 * saved ones while `workflow` is the saved workflow, else the defaults), and
 * which required ones are still empty.
 */
export function useWorkflowInputs(
  workflow: string,
  saved?: { workflow?: string; inputs?: Record<string, unknown> | null },
) {
  const list = useWorkflowList();
  const specs = (list.data ?? []).find((w) => w.name === workflow)?.inputs;
  const [values, setValues] = useState<Record<string, string>>({});
  const savedInputs = workflow === saved?.workflow ? saved?.inputs : null;
  useEffect(() => {
    setValues(initialInputValues(specs, savedInputs));
  }, [specs, savedInputs]);
  return {
    specs,
    values,
    setValues,
    missing: missingRequired(specs, values),
  };
}
