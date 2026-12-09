import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Switch } from "@/components/ui/switch";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import type { InputSpecs } from "@/lib/workflow-inputs";

/**
 * One field per input a workflow declares, with its description and default:
 * what a run is started with, instead of `max=2` typed into the task.
 *
 * `templates` (webhook triggers) makes every field plain text, so a value can
 * be `{{body.count}}`, filled in per delivery.
 */
export function InputFields({
  specs,
  values,
  onChange,
  templates = false,
}: {
  specs: InputSpecs | undefined;
  values: Record<string, string>;
  onChange: (values: Record<string, string>) => void;
  templates?: boolean;
}) {
  const entries = Object.entries(specs ?? {});
  if (entries.length === 0) return null;
  const set = (name: string, v: string) => onChange({ ...values, [name]: v });
  return (
    <fieldset className="flex flex-col gap-3 rounded-md border border-border p-3">
      <legend className="px-1 text-xs font-medium text-muted-foreground">
        Inputs
      </legend>
      {entries.map(([name, spec]) => {
        const id = `input-${name}`;
        const value = values[name] ?? "";
        const hint = [
          spec.description,
          spec.default !== undefined ? `Default: ${spec.default}` : null,
          templates ? "Can use {{body.x}} or {{headers.name}}." : null,
        ]
          .filter(Boolean)
          .join(" · ");
        let field;
        if (!templates && spec.type === "boolean") {
          field = (
            <Switch
              id={id}
              checked={value === "true"}
              onCheckedChange={(on) => set(name, on ? "true" : "false")}
            />
          );
        } else if (!templates && spec.options && spec.options.length > 0) {
          field = (
            <Select value={value} onValueChange={(v) => set(name, v ?? "")}>
              <SelectTrigger id={id} className="w-full">
                <SelectValue placeholder="Choose…" />
              </SelectTrigger>
              <SelectContent>
                {spec.options.map((o) => (
                  <SelectItem key={o} value={o}>
                    {o}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          );
        } else {
          const numeric =
            !templates && (spec.type === "integer" || spec.type === "number");
          field = (
            <Input
              id={id}
              value={value}
              inputMode={numeric ? "decimal" : undefined}
              onChange={(e) => set(name, e.target.value)}
              placeholder={spec.default ?? ""}
            />
          );
        }
        return (
          <div key={name} className="flex flex-col gap-1.5">
            <Label htmlFor={id} className="text-xs">
              <code className="font-mono">{name}</code>
              {spec.required && <span className="text-destructive">*</span>}
            </Label>
            {field}
            {hint && (
              <span className="text-[11px] text-muted-foreground">{hint}</span>
            )}
          </div>
        );
      })}
    </fieldset>
  );
}
