/**
 * Data layer for provider credentials (`/api/credentials`). The list endpoint
 * only reports whether each provider is configured — secret values are never
 * returned, so the editor form is always blank and only ever *sends* values.
 */
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { apiJson } from "./api";

export interface ProviderCredential {
  provider: string;
  configured: boolean;
  /** Whether this provider's dashboard usage card is shown (default true). */
  showUsageCard?: boolean;
}

export function useCredentials() {
  return useQuery<ProviderCredential[], Error>({
    queryKey: ["credentials"],
    queryFn: ({ signal }) =>
      apiJson<ProviderCredential[]>("/api/credentials", { signal }),
  });
}

export function useSetCredential() {
  const qc = useQueryClient();
  return useMutation<
    { saved: boolean; provider: string },
    Error,
    { provider: string; fields: Record<string, string> }
  >({
    mutationFn: ({ provider, fields }) =>
      apiJson(`/api/credentials/${encodeURIComponent(provider)}`, {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ fields }),
      }),
    onSuccess: () => {
      qc.invalidateQueries({ queryKey: ["credentials"] });
      // A usage-card visibility toggle lives on the credential — refetch usage.
      qc.invalidateQueries({ queryKey: ["usage"] });
      // A Claude credential carries its plan, shown with the accounts.
      qc.invalidateQueries({ queryKey: ["claude-accounts"] });
    },
  });
}

// ---------------------------------------------------------------------------
// Per-project credentials (`/api/projects/{project}/credentials`).
//
// Project-scoped keys override the global ones for that project (with the
// global value as fallback). The server allowlists which providers may be set
// per project. As with the global API, secret values are never returned —
// `configured` only reports presence.
// ---------------------------------------------------------------------------

/**
 * Provider fields that can be overridden per project.
 *
 * Linear is deliberately absent: the identity connected to Linear is the *app*
 * (an `actor=app` OAuth install), which is the same for every project, so it is
 * a single global credential on the Credentials page.
 */
export const PROJECT_CREDENTIALS: { provider: string; field: string }[] = [
  { provider: "github", field: "token" },
  { provider: "github", field: "git_author_email" },
  // Only the slug is per project; the token and org are global.
  { provider: "sentry", field: "sentry_project" },
  // Where this project's uploads go; the access key is global.
  { provider: "s3", field: "s3_bucket" },
  { provider: "s3", field: "s3_folder" },
];

export function useProjectCredentials(project: string | null) {
  return useQuery<ProviderCredential[], Error>({
    queryKey: ["project-credentials", project],
    enabled: !!project,
    queryFn: ({ signal }) =>
      apiJson<ProviderCredential[]>(
        `/api/projects/${encodeURIComponent(project!)}/credentials`,
        { signal },
      ),
  });
}

export function useSetProjectCredential(project: string | null) {
  const qc = useQueryClient();
  return useMutation<
    unknown,
    Error,
    { provider: string; fields: Record<string, string> }
  >({
    mutationFn: ({ provider, fields }) =>
      apiJson(
        `/api/projects/${encodeURIComponent(project!)}/credentials/${encodeURIComponent(provider)}`,
        {
          method: "PUT",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ fields }),
        },
      ),
    onSuccess: () => {
      qc.invalidateQueries({ queryKey: ["project-credentials", project] });
    },
  });
}

export function useDeleteProjectCredential(project: string | null) {
  const qc = useQueryClient();
  return useMutation<unknown, Error, string>({
    mutationFn: (provider) =>
      apiJson(
        `/api/projects/${encodeURIComponent(project!)}/credentials/${encodeURIComponent(provider)}`,
        { method: "DELETE" },
      ),
    onSuccess: () => {
      qc.invalidateQueries({ queryKey: ["project-credentials", project] });
    },
  });
}

// ---------------------------------------------------------------------------
// Per-project build environment variables (`/api/projects/{project}/env`).
//
// Free-form KEY=VALUE pairs injected into a run's process env and written to a
// `.env.local` in the worktree. Unlike the secret credentials above, values ARE
// returned (the editor shows/edits them) — they're a project's build config.
// ---------------------------------------------------------------------------

export interface ProjectEnv {
  vars: Record<string, string>;
}

export function useProjectEnv(project: string | null) {
  return useQuery<ProjectEnv, Error>({
    queryKey: ["project-env", project],
    enabled: !!project,
    queryFn: ({ signal }) =>
      apiJson<ProjectEnv>(`/api/projects/${encodeURIComponent(project!)}/env`, {
        signal,
      }),
  });
}

export function useSetProjectEnv(project: string | null) {
  const qc = useQueryClient();
  return useMutation<unknown, Error, Record<string, string>>({
    mutationFn: (vars) =>
      apiJson(`/api/projects/${encodeURIComponent(project!)}/env`, {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ vars }),
      }),
    onSuccess: () =>
      qc.invalidateQueries({ queryKey: ["project-env", project] }),
  });
}

/** Kimi-for-Coding OAuth device-login (server-driven). */
export interface KimiConnectStart {
  user_code: string;
  verification_uri: string;
  device_code: string;
  interval: number;
  expires_in: number;
}

export interface KimiPoll {
  status: "pending" | "connected" | "error";
  message?: string;
}

export function startKimiConnect(): Promise<KimiConnectStart> {
  return apiJson<KimiConnectStart>("/api/credentials/kimi/connect/start", {
    method: "POST",
  });
}

export function pollKimiConnect(deviceCode: string): Promise<KimiPoll> {
  return apiJson<KimiPoll>("/api/credentials/kimi/connect/poll", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ device_code: deviceCode }),
  });
}

/** Codex (ChatGPT) OAuth browser/PKCE login (server-driven, paste-redirect). */
export interface CodexConnectStart {
  authorize_url: string;
  state: string;
  verifier: string;
  redirect_uri: string;
}

export function startCodexConnect(): Promise<CodexConnectStart> {
  return apiJson<CodexConnectStart>("/api/credentials/codex/connect/start", {
    method: "POST",
  });
}

export interface CodexConnectResult extends KimiPoll {
  /** The account the sign-in landed in: an existing one, or a new one. */
  account?: string | null;
}

/**
 * Exchange the pasted redirect URL (or bare code) for tokens. Signing in as a
 * ChatGPT account already connected refreshes it; another one is added, named
 * `label` when given.
 */
export function completeCodexConnect(
  redirect: string,
  state: string,
  verifier: string,
  label?: string,
): Promise<CodexConnectResult> {
  return apiJson<CodexConnectResult>(
    "/api/credentials/codex/connect/complete",
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ redirect, state, verifier, label }),
    },
  );
}

export function useDeleteCredential() {
  const qc = useQueryClient();
  return useMutation<{ deleted: boolean; provider: string }, Error, string>({
    mutationFn: (provider) =>
      apiJson(`/api/credentials/${encodeURIComponent(provider)}`, {
        method: "DELETE",
      }),
    onSuccess: () => {
      qc.invalidateQueries({ queryKey: ["credentials"] });
      qc.invalidateQueries({ queryKey: ["usage"] });
    },
  });
}
