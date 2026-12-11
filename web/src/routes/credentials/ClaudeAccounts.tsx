import { useState } from "react";
import { IconPlus, IconTrash } from "@tabler/icons-react";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { Textarea } from "@/components/ui/textarea";
import { LANE_FOR_CREDENTIAL } from "@/lib/billing";
import {
  type ClaudeAccountRow,
  describePlan,
  useAddClaudeAccount,
  useClaudeAccounts,
  useRemoveClaudeAccount,
  useUpdateClaudeAccount,
} from "@/lib/claude-accounts";
import { useDeleteCredential, useSetCredential } from "@/lib/credentials";
import { BillingFields } from "./BillingFields";

/** The first account's id; its credential is `claude`, the others `claude:<id>`. */
const FIRST = "default";
const FIELD = "credentials_json";

function credentialKey(id: string): string {
  return id === FIRST ? "claude" : `claude:${id}`;
}

/** Plan sizes to pick from; "auto" reads the plan from the credential. */
const SIZES: { value: string; label: string }[] = [
  { value: "auto", label: "Plan: auto" },
  { value: "1", label: "Plan: Pro" },
  { value: "5", label: "Plan: Max 5x" },
  { value: "20", label: "Plan: Max 20x" },
];

function PlanSize({ row }: { row: ClaudeAccountRow }) {
  const update = useUpdateClaudeAccount();
  const a = row.account;
  const value = a.weight_source === "override" ? String(a.weight) : "auto";
  const options = SIZES.some((s) => s.value === value)
    ? SIZES
    : [...SIZES, { value, label: `Custom (${a.weight})` }];
  return (
    <Select
      value={value}
      onValueChange={(v) =>
        v &&
        update.mutate({ id: a.id, plan_weight: v === "auto" ? 0 : Number(v) })
      }
    >
      <SelectTrigger className="w-40" aria-label={`Plan size of ${a.label}`}>
        <SelectValue>
          {(v: string | null) =>
            options.find((o) => o.value === v)?.label ?? v ?? ""
          }
        </SelectValue>
      </SelectTrigger>
      <SelectContent>
        {options.map((o) => (
          <SelectItem key={o.value} value={o.value}>
            {o.label}
          </SelectItem>
        ))}
      </SelectContent>
    </Select>
  );
}

/** Where the credential comes from, said once, next to the box it goes in. */
function CredentialHelp() {
  return (
    <p className="text-xs text-muted-foreground">
      On a machine where you've run <code>claude login</code>, copy the whole of{" "}
      <code>~/.claude/.credentials.json</code> and paste it here. It carries a
      refresh token, so it renews itself.
    </p>
  );
}

/**
 * Paste a credential for one account: a new one, or a replacement. Shown only
 * while someone is doing that, so a connected account is a row, not an empty
 * box that looks like something is missing.
 */
function CredentialForm({
  id,
  label,
  connected,
  onDone,
}: {
  id: string;
  label: string;
  connected: boolean;
  onDone: () => void;
}) {
  const save = useSetCredential();
  const clear = useDeleteCredential();
  const [json, setJson] = useState("");
  const inputId = `claude-credential-${id}`;
  return (
    <form
      className="flex flex-col gap-2 rounded-lg bg-muted/40 p-3"
      onSubmit={(e) => {
        e.preventDefault();
        if (!json.trim()) return;
        save.mutate(
          { provider: credentialKey(id), fields: { [FIELD]: json.trim() } },
          { onSuccess: onDone },
        );
      }}
    >
      <Label htmlFor={inputId}>
        {connected ? `New credential for ${label}` : `Credential for ${label}`}
      </Label>
      <Textarea
        id={inputId}
        rows={4}
        value={json}
        onChange={(e) => setJson(e.target.value)}
        placeholder='{"claudeAiOauth": { … }}'
        className="font-mono text-xs"
        autoFocus
      />
      <CredentialHelp />
      <div className="flex items-center gap-2">
        <Button type="submit" disabled={!json.trim() || save.isPending}>
          {save.isPending ? "Saving…" : "Save credential"}
        </Button>
        <Button type="button" variant="ghost" onClick={onDone}>
          Cancel
        </Button>
        {save.isError && (
          <span className="text-xs text-destructive">{save.error.message}</span>
        )}
        {connected && (
          <Button
            type="button"
            variant="ghost"
            className="ml-auto"
            disabled={clear.isPending}
            onClick={() => {
              if (
                window.confirm(
                  `Disconnect “${label}”? Its credential is deleted and runs stop using it until you paste a new one.`,
                )
              )
                clear.mutate(credentialKey(id), { onSuccess: onDone });
            }}
          >
            <IconTrash /> Disconnect
          </Button>
        )}
      </div>
    </form>
  );
}

function AccountRow({
  row,
  editing,
  onEdit,
}: {
  row: ClaudeAccountRow;
  editing: boolean;
  onEdit: (open: boolean) => void;
}) {
  const remove = useRemoveClaudeAccount();
  const a = row.account;
  const first = a.id === FIRST;
  return (
    <div className="flex flex-col gap-3 px-4 py-3">
      <div className="flex flex-wrap items-center gap-3">
        <div className="min-w-0 flex-1">
          <div className="flex flex-wrap items-center gap-2 text-sm font-medium">
            {a.label}
            {a.connected ? (
              <Badge variant="success">connected</Badge>
            ) : (
              <Badge variant="outline">no credential</Badge>
            )}
            {row.running > 0 && (
              <Badge variant="secondary">
                {row.running} run{row.running === 1 ? "" : "s"} now
              </Badge>
            )}
          </div>
          <div className="text-xs text-muted-foreground">
            {a.connected ? describePlan(a) : "Paste its credential to use it."}
          </div>
        </div>
        <div className="flex items-center gap-2">
          {a.connected && <PlanSize row={row} />}
          {!editing && (
            <Button
              variant={a.connected ? "outline" : "default"}
              onClick={() => onEdit(true)}
            >
              {a.connected ? "Replace credential" : "Add credential"}
            </Button>
          )}
          {!first && (
            <Button
              variant="ghost"
              size="icon"
              aria-label={`Remove ${a.label}`}
              title="Remove this account"
              disabled={remove.isPending}
              onClick={() => {
                if (
                  window.confirm(
                    `Remove the Claude account “${a.label}”? Runs stop using it, and its credential and settings are deleted.`,
                  )
                )
                  remove.mutate(a.id);
              }}
            >
              <IconTrash />
            </Button>
          )}
        </div>
      </div>
      {editing && (
        <CredentialForm
          id={a.id}
          label={a.label}
          connected={a.connected}
          onDone={() => onEdit(false)}
        />
      )}
    </div>
  );
}

/**
 * A new account in one step: its name and its credential together. The
 * server makes the account first (that gives it its id), then the credential
 * is saved against it; if that second call fails the account is still listed,
 * as "no credential", with the same button to finish it.
 */
function AddAccountForm({ onDone }: { onDone: () => void }) {
  const add = useAddClaudeAccount();
  const save = useSetCredential();
  const [label, setLabel] = useState("");
  const [json, setJson] = useState("");
  const busy = add.isPending || save.isPending;
  const error = add.error ?? save.error;
  return (
    <form
      className="flex flex-col gap-3 rounded-lg border border-border p-4"
      onSubmit={(e) => {
        e.preventDefault();
        if (!label.trim() || !json.trim()) return;
        add.mutate(label.trim(), {
          onSuccess: ({ provider }) =>
            save.mutate(
              { provider, fields: { [FIELD]: json.trim() } },
              { onSuccess: onDone },
            ),
        });
      }}
    >
      <div className="text-sm font-medium">Add a Claude account</div>
      <div className="flex flex-col gap-1.5">
        <Label htmlFor="claude-new-name">Name</Label>
        <Input
          id="claude-new-name"
          value={label}
          onChange={(e) => setLabel(e.target.value)}
          placeholder="e.g. Team Max 20x"
          autoFocus
        />
      </div>
      <div className="flex flex-col gap-1.5">
        <Label htmlFor="claude-new-credential">Credential</Label>
        <Textarea
          id="claude-new-credential"
          rows={4}
          value={json}
          onChange={(e) => setJson(e.target.value)}
          placeholder='{"claudeAiOauth": { … }}'
          className="font-mono text-xs"
        />
        <CredentialHelp />
      </div>
      <div className="flex items-center gap-2">
        <Button type="submit" disabled={!label.trim() || !json.trim() || busy}>
          {busy ? "Adding…" : "Add account"}
        </Button>
        <Button type="button" variant="ghost" onClick={onDone}>
          Cancel
        </Button>
        {error && (
          <span className="text-xs text-destructive">{error.message}</span>
        )}
      </div>
    </form>
  );
}

/**
 * The Claude subscription dialog: the accounts runs share, then what they
 * cost. Every account, the first included, is a row with the same controls.
 */
export function ClaudeAccounts() {
  const accounts = useClaudeAccounts();
  const [editing, setEditing] = useState<string | null>(null);
  const [adding, setAdding] = useState(false);
  const rows = accounts.data ?? [];
  // The server lists the first account only once it has a credential or a
  // row; before that it is still the one to connect first.
  const list: ClaudeAccountRow[] = rows.some((r) => r.account.id === FIRST)
    ? rows
    : [
        {
          account: {
            id: FIRST,
            label: "Claude",
            tier: null,
            weight: 1,
            weight_source: "default",
            connected: false,
          },
          running: 0,
        },
        ...rows,
      ];
  const connected = rows.filter((r) => r.account.connected).length;
  const lane = LANE_FOR_CREDENTIAL["claude"];

  return (
    <div className="flex flex-col gap-6">
      <div>
        <h2 className="text-base font-semibold">Claude (subscription)</h2>
        <p className="mt-1 text-sm text-muted-foreground">
          Runs use the official Claude Code CLI, signed in with your Claude
          subscription.{" "}
          {connected > 1
            ? `${connected} accounts are connected: each run uses the one with the most room left, counting a Max 20x as twenty Pros, and moves to another when it reaches a usage limit.`
            : "Add more accounts and runs share them: each uses the one with the most room left and moves to another at a usage limit."}
        </p>
      </div>

      <section className="flex flex-col gap-3">
        <h3 className="text-xs font-semibold uppercase tracking-wide text-muted-foreground">
          Accounts
        </h3>
        {accounts.isError ? (
          <p className="text-sm text-destructive">{accounts.error.message}</p>
        ) : (
          <div className="divide-y divide-border rounded-lg border border-border">
            {list.map((row) => (
              <AccountRow
                key={row.account.id}
                row={row}
                editing={editing === row.account.id}
                onEdit={(open) => setEditing(open ? row.account.id : null)}
              />
            ))}
          </div>
        )}
        {adding ? (
          <AddAccountForm onDone={() => setAdding(false)} />
        ) : (
          <Button
            variant="outline"
            className="self-start"
            onClick={() => {
              setEditing(null);
              setAdding(true);
            }}
          >
            <IconPlus /> Add account
          </Button>
        )}
      </section>

      {/* Draws its own "Subscription cost" heading and divider. */}
      {lane && <BillingFields lane={lane} />}
    </div>
  );
}
