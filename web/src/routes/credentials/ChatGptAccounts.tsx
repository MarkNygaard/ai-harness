import { useState } from "react";
import { IconExternalLink, IconPlus, IconTrash } from "@tabler/icons-react";
import { useQueryClient } from "@tanstack/react-query";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import {
  type CodexAccount,
  CODEX_ACCOUNTS_KEY,
  describeCodexPlan,
  useCodexAccounts,
  useRemoveCodexAccount,
} from "@/lib/codex-accounts";
import {
  type CodexConnectStart,
  completeCodexConnect,
  startCodexConnect,
} from "@/lib/credentials";
import { BillingFields } from "./BillingFields";

/**
 * The ChatGPT sign-in, as steps. It is OpenAI's browser login: the browser
 * ends on a `localhost` address that doesn't load, and that address is what
 * the server needs. (PKCE, not device-code: device-code needs a ChatGPT
 * workspace setting many accounts don't have.) Used to add an account and to
 * sign one in again; which account it lands on is whichever one the person
 * signs in as.
 */
function SignIn({
  newAccount,
  accountLabel,
  onDone,
}: {
  /** Adding an account: ask for a name. */
  newAccount: boolean;
  /** Signing in again: the account it is for, to say so. */
  accountLabel?: string;
  onDone: () => void;
}) {
  const qc = useQueryClient();
  const [start, setStart] = useState<CodexConnectStart | null>(null);
  const [name, setName] = useState("");
  const [redirect, setRedirect] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function open() {
    setError(null);
    try {
      const s = await startCodexConnect();
      setStart(s);
      window.open(s.authorize_url, "_blank", "noopener");
    } catch (e) {
      setError((e as Error).message);
    }
  }

  async function complete() {
    if (!start || !redirect.trim()) return;
    setError(null);
    setBusy(true);
    try {
      const r = await completeCodexConnect(
        redirect.trim(),
        start.state,
        start.verifier,
        newAccount ? name.trim() || undefined : undefined,
      );
      if (r.status === "connected") {
        qc.invalidateQueries({ queryKey: CODEX_ACCOUNTS_KEY });
        qc.invalidateQueries({ queryKey: ["credentials"] });
        qc.invalidateQueries({ queryKey: ["usage"] });
        onDone();
      } else {
        setError(r.message ?? "The sign-in didn't go through. Start again.");
      }
    } catch (e) {
      setError((e as Error).message);
    } finally {
      setBusy(false);
    }
  }

  return (
    <form
      className="flex flex-col gap-3 rounded-lg border border-border p-4"
      onSubmit={(e) => {
        e.preventDefault();
        void complete();
      }}
    >
      <div className="text-sm font-medium">
        {newAccount
          ? "Add a ChatGPT account"
          : `Sign in again${accountLabel ? ` as ${accountLabel}` : ""}`}
      </div>
      {newAccount && (
        <div className="flex flex-col gap-1.5">
          <Label htmlFor="chatgpt-new-name">Name (optional)</Label>
          <Input
            id="chatgpt-new-name"
            value={name}
            onChange={(e) => setName(e.target.value)}
            placeholder="e.g. Work Pro. Without one, the account's email is used."
          />
        </div>
      )}
      <ol className="flex list-decimal flex-col gap-3 pl-5 text-sm">
        <li>
          <div className="flex flex-wrap items-center gap-2">
            <Button
              type="button"
              variant={start ? "outline" : "default"}
              onClick={() => void open()}
            >
              <IconExternalLink /> Open the ChatGPT sign-in
            </Button>
            {start && (
              <a
                href={start.authorize_url}
                target="_blank"
                rel="noopener noreferrer"
                className="text-xs text-muted-foreground underline-offset-2 hover:underline"
              >
                Didn't open? Use this link.
              </a>
            )}
          </div>
        </li>
        <li className="text-muted-foreground">
          Sign in{newAccount ? " with the account to add" : ""}. Your browser
          then lands on a <code>localhost:1455</code> page that doesn't load.
          That's expected.
        </li>
        <li>
          <div className="flex flex-col gap-1.5">
            <Label htmlFor="chatgpt-redirect">Paste that page's address</Label>
            <Input
              id="chatgpt-redirect"
              value={redirect}
              onChange={(e) => setRedirect(e.target.value)}
              placeholder="http://localhost:1455/auth/callback?code=…"
              className="font-mono text-xs"
              disabled={!start}
            />
          </div>
        </li>
      </ol>
      <div className="flex items-center gap-2">
        <Button type="submit" disabled={!start || !redirect.trim() || busy}>
          {busy ? "Connecting…" : "Connect"}
        </Button>
        <Button type="button" variant="ghost" onClick={onDone}>
          Cancel
        </Button>
        {error && <span className="text-xs text-destructive">{error}</span>}
      </div>
    </form>
  );
}

function AccountRow({
  account: a,
  signingIn,
  onSignIn,
}: {
  account: CodexAccount;
  signingIn: boolean;
  onSignIn: (open: boolean) => void;
}) {
  const remove = useRemoveCodexAccount();
  const [note, setNote] = useState<string | null>(null);
  const plan = describeCodexPlan(a.plan);
  const detail = [a.email !== a.label ? a.email : null, plan]
    .filter(Boolean)
    .join(" · ");
  return (
    <div className="flex flex-col gap-3 px-4 py-3">
      <div className="flex flex-wrap items-center gap-3">
        <div className="min-w-0 flex-1">
          <div className="flex flex-wrap items-center gap-2 text-sm font-medium">
            {a.label}
            {a.connected ? (
              <Badge variant="success">connected</Badge>
            ) : (
              <Badge variant="outline">signed out</Badge>
            )}
          </div>
          <div className="text-xs text-muted-foreground">
            {a.connected ? detail || "ChatGPT" : "Sign in again to use it."}
          </div>
          {note && <div className="text-xs text-muted-foreground">{note}</div>}
        </div>
        <div className="flex items-center gap-2">
          {!signingIn && (
            <Button
              variant={a.connected ? "outline" : "default"}
              onClick={() => onSignIn(true)}
            >
              Sign in again
            </Button>
          )}
          <Button
            variant="ghost"
            size="icon"
            aria-label={`Remove ${a.label}`}
            title="Remove this account"
            disabled={remove.isPending}
            onClick={() => {
              if (
                window.confirm(
                  `Remove the ChatGPT account “${a.label}”? Runs stop using it, and its login is removed.`,
                )
              )
                remove.mutate(a.id, { onSuccess: (r) => setNote(r.note) });
            }}
          >
            <IconTrash />
          </Button>
        </div>
      </div>
      {remove.isError && (
        <p className="text-xs text-destructive">{remove.error.message}</p>
      )}
      {signingIn && (
        <SignIn
          newAccount={false}
          accountLabel={a.email ?? a.label}
          onDone={() => onSignIn(false)}
        />
      )}
    </div>
  );
}

/**
 * The ChatGPT subscription dialog: the accounts runs share, then what they
 * cost. Laid out like the Claude one, so the two read the same way.
 */
export function ChatGptAccounts() {
  const accounts = useCodexAccounts();
  const [signingIn, setSigningIn] = useState<string | null>(null);
  const [adding, setAdding] = useState(false);
  const rows = accounts.data ?? [];
  const connected = rows.filter((a) => a.connected).length;

  return (
    <div className="flex flex-col gap-6">
      <div>
        <h2 className="text-base font-semibold">ChatGPT (subscription)</h2>
        <p className="mt-1 text-sm text-muted-foreground">
          Runs use your ChatGPT subscription for the <code>openai-codex/*</code>{" "}
          models on Pi.{" "}
          {connected > 1
            ? `${connected} accounts are connected: each run uses the one with the most room left and moves to another when it reaches a usage limit.`
            : "Add more accounts and runs share them: each uses the one with the most room left and moves to another at a usage limit."}
        </p>
      </div>

      <section className="flex flex-col gap-3">
        <h3 className="text-xs font-semibold uppercase tracking-wide text-muted-foreground">
          Accounts
        </h3>
        {accounts.isError ? (
          <p className="text-sm text-destructive">{accounts.error.message}</p>
        ) : rows.length > 0 ? (
          <div className="divide-y divide-border rounded-lg border border-border">
            {rows.map((a) => (
              <AccountRow
                key={a.id}
                account={a}
                signingIn={signingIn === a.id}
                onSignIn={(open) => {
                  setAdding(false);
                  setSigningIn(open ? a.id : null);
                }}
              />
            ))}
          </div>
        ) : (
          !accounts.isPending && (
            <p className="text-sm text-muted-foreground">
              No ChatGPT account is connected yet.
            </p>
          )
        )}
        {adding ? (
          <SignIn newAccount onDone={() => setAdding(false)} />
        ) : (
          <Button
            variant={rows.length > 0 ? "outline" : "default"}
            className="self-start"
            onClick={() => {
              setSigningIn(null);
              setAdding(true);
            }}
          >
            <IconPlus /> {rows.length > 0 ? "Add account" : "Connect ChatGPT"}
          </Button>
        )}
      </section>

      {/* Draws its own "Subscription cost" heading and divider. */}
      <BillingFields lane="gpt" />
    </div>
  );
}
