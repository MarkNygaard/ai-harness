/**
 * Several ChatGPT subscriptions. Each "Connect ChatGPT" sign-in is an account;
 * omp keeps their logins side by side and moves a run to another when one
 * reaches its limit, so there is no plan size to set here.
 */
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { apiJson } from "./api";

export interface CodexAccount {
  id: string;
  label: string;
  /** The email the account signed in with. */
  email: string | null;
  /** The ChatGPT plan, e.g. `plus`, `pro`, `team`. */
  plan: string | null;
  account_id: string | null;
  /** Whether omp holds an active login for it. */
  connected: boolean;
}

export const CODEX_ACCOUNTS_KEY = ["codex-accounts"];

export function useCodexAccounts() {
  return useQuery<CodexAccount[], Error>({
    queryKey: CODEX_ACCOUNTS_KEY,
    queryFn: async ({ signal }) =>
      (
        await apiJson<{ accounts: CodexAccount[] }>("/api/codex-accounts", {
          signal,
        })
      ).accounts,
    retry: false,
  });
}

export function useRemoveCodexAccount() {
  const qc = useQueryClient();
  return useMutation<{ removed: boolean; note: string | null }, Error, string>({
    mutationFn: (id) =>
      apiJson(`/api/codex-accounts/${encodeURIComponent(id)}`, {
        method: "DELETE",
      }),
    onSuccess: () => {
      qc.invalidateQueries({ queryKey: CODEX_ACCOUNTS_KEY });
      qc.invalidateQueries({ queryKey: ["credentials"] });
      qc.invalidateQueries({ queryKey: ["usage"] });
    },
  });
}

/** "Plus", "Pro", "Team"…, from the plan id the token carries. */
export function describeCodexPlan(plan: string | null): string | null {
  if (!plan) return null;
  return plan.charAt(0).toUpperCase() + plan.slice(1);
}
