# ai-harness — Agent & Contributor Rules

This is the canonical guide for both humans and AI agents working in this repo.

## Project

`ai-harness` is a Rust-native orchestration layer for AI coding agents. It
constructs prompts and manages lifecycle — the agents (Claude Code, Pi/Kimi,
Cursor) decide how to execute. It runs as a single container (Kubernetes **or**
plain Docker) backed by Postgres; runs are triggered from the **web UI**, an
**MCP-over-HTTP** endpoint, or a **cron-polled Linear poller**, execute
**user-authored workflow DAGs** in an isolated git worktree, and provision
per-project **toolchains on demand** via `mise`. Originally seeded from
[majiayu000/harness](https://github.com/majiayu000/harness) (MIT); substantial
portions of its runtime are still used.

- The current code is authoritative for design; the architecture/glossary below
  is the in-repo overview.
- Authoring workflow DAGs (node types, `when:`/`$node.output`/`output_format`,
  `trigger_rule`, good-practices): [site/content/docs/workflows/authoring.mdx](site/content/docs/workflows/authoring.mdx).
- User-facing documentation lives in [site/content/docs/](site/content/docs/)
  and is published by the site; `docs/` now holds internal material only.
- Inherited design specs in [docs/reference/](docs/reference/) are **background
  only** — they describe majiayu's design at seed time and may have drifted.
  Verify against the current code before relying on them.

## Language

All outputs MUST be in English: code comments, documentation, commit messages,
PR titles/descriptions, prompt templates (`prompts.rs`), CLI help, and error
messages.

## Build & verify

**Scope verification to what you changed — do NOT run the whole workspace after
every small edit.** This is a large Rust workspace; a full `--workspace` compile
is minutes. Match the verify to the change:

- **Web-only change** (only `web/**` touched): run **`cd web && bunx tsc --noEmit
  && bunx vitest run && bunx vite build`**. Do **NOT** run any `cargo` command —
  no Rust was touched, and compiling the workspace just to check a `.tsx` edit is
  pure waste.
- **Site-only change** (only `site/**` touched — landing page or user docs): run
  **`cd site && bunx tsc --noEmit && bunx next build`**. No `cargo`, and no `web`
  build either. If you edited `web/src/styles/theme.css`, verify **both** `web`
  and `site` — they share it.
- **Single-crate Rust change**: `cargo test -p <crate>` and `cargo clippy -p <crate>`
  for the crate(s) you edited (plus direct dependents if you changed a public API).
- **Cross-cutting Rust change** (enum variant, shared trait, workspace dep): the
  wider `cargo check --workspace` is justified — exhaustive match / API breakage
  needs it.

Always: `cargo fmt --all` (or `cd web && bunx prettier`) before committing.

**Two verify tiers — quick pre-check vs. the full gate:**

- **Quick pre-check** (an early/mid-pipeline sanity gate — NOT the full suite):
  `cargo fmt --all --check`, `RUSTFLAGS="-Dwarnings" cargo clippy --workspace
  --all-targets`, `cargo build --workspace`. Fast; catches format/lint/compile
  breakage without paying for the whole test run.
- **Full gate — run it once, at the end, not per-edit.** Before a PR is finalized
  run: `RUSTFLAGS="-Dwarnings" cargo clippy --workspace --all-targets`, then
  `cargo nextest run --workspace`. (No separate `cargo check` — `clippy --all-targets`
  already type-checks every target, so a preceding `check` is redundant work.)
  nextest must be installed (`cargo install cargo-nextest --locked`);
  `.config/nextest.toml` defines the `serial-db` group that serializes
  Postgres-backed tests (harness-persist + harness-core `db::tests` and `db_pg::tests`)
  to avoid `CREATE SCHEMA` races.
  This is the single authoritative gate; the per-edit loop above stays scoped
  and fast.
- When adding an enum variant, grep ALL match sites and update them — CI uses
  exhaustive match checks.
- Dead code in `#[cfg(test)]` modules still trips `-D warnings` in CI — delete
  unused test helpers instead of `#[allow(dead_code)]`.
- Pre-commit hook (`.githooks/pre-commit`) runs fmt + clippy + test. After
  cloning, activate with: `git config core.hooksPath .githooks` (the workspace
  `build.rs` also auto-configures this).
- The public site (`site/`) is a separate Next.js static export — landing page
  plus the user docs in `site/content/docs/`. It is **not** embedded in the
  server binary and is deployed on its own; see [site/README.md](site/README.md).
  The product name lives in `site/lib/config.ts` and nowhere else in `site/app`.
- The web dashboard is bundled into `harness-server` at build time via `bun`
  (see `crates/harness-server/build.rs`). For Rust-only iteration,
  `HARNESS_SKIP_WEB_BUILD=1` skips `bun` and embeds the existing `web/dist`;
  it **fails** when `web/dist` has not been built. On a machine with no `bun`
  and no `web/dist`, leave the variable unset instead: a non-release build then
  embeds a stub UI. Release builds require `bun` and a built `web/dist`. The `web/` app depends on `sdk/typescript` for
  shared API types.

## Web UI

**Use the shadcn component if one exists.** `web/src/components/ui/` is the
source of truth for what a control looks like — `Button`, `Input`, `Select`,
`Card`, `Dialog`, `DropdownMenu`, `Badge`, `Tabs`, and the rest. Import from
there rather than styling a raw `<input>`, `<select>` or `<button>`.

- **Missing a primitive?** Add it: `cd web && bunx shadcn@latest add <name>`.
  The project is configured for the `base-nova` style over `@base-ui/react`
  (see `web/components.json`), so the registry version fits the theme and the
  existing components. Hand-writing a wrapper is a last resort, and only when
  the registry genuinely has no equivalent.
- **Never copy a class string between files.** Local `inputCls`-style constants
  are how two controls end up 4px apart with nothing saying which is right —
  they are a duplicate definition of something `ui/` already defines. Several
  files still carry one; do not add another, and prefer removing the one you
  touch.
- Sizes come from the component's own variants. Mixing `size="sm"` (h-7) with a
  default-size control (h-8) in the same row is the usual cause of a row that
  looks subtly wrong.
- Theme tokens, not literal colours: `bg-card`, `text-muted-foreground`,
  `border-border`. Both themes are defined in `web/src/styles/globals.css`, and
  a hard-coded hex only works in one of them. A brand mark is the exception,
  and only when the colour reads on both grounds.
- `web/` is **not** prettier-clean as committed. Scope formatting to the files
  you changed (`bunx prettier --write <paths>`); a bare `--write` reformats
  dozens of untouched files into your diff.

## Architecture & glossary

The harness builds prompts and manages lifecycle; agents execute. Key crates:
`harness-dag` (DAG model + executor, `RunEvent`/`NodeMeta`), `harness-sources`
(Linear client — discovery/preview/mutations), `harness-runner` (agent dispatch,
`LocalRunner`, worktree isolation, bundled default workflows + commands),
`harness-server` (HTTP/axum API, bundled web UI, runs/MCP/Linear routes + the
poller), `harness-persist` (Postgres stores), `harness-agents` (Claude Code CLI
adapters). Key terms:

| Term | Meaning | Location |
|---|---|---|
| **workflow runtime** | Orchestration layer that decides what happens next; event-sourced state machine with a command outbox. | `crates/harness-workflow/src/runtime/` |
| **agent runtime** (`CodeAgent` / `AgentAdapter`) | Agent abstraction; receives an `AgentRequest`, returns a stream or response. | `crates/harness-core/src/agent.rs`, `crates/harness-agents/src/` |
| **`RuntimeKind`** | Label the workflow layer attaches to an agent type (`ClaudeCode` / `AnthropicApi` / `RemoteHost`). | `crates/harness-workflow/src/runtime/model.rs` |
| **task** | Legacy execution unit; being migrated to flow through the workflow runtime. | `crates/harness-server/src/task_runner/` |
| **runtime host** | Process instance that executes runtime jobs. | `crates/harness-server/src/runtime_hosts.rs` |

There is no type literally named `AgentRuntime`. Prefer the precise names above.

- Avoid `Command::new("gh")` / `Command::new("git")` inside harness crates —
  git/GitHub interaction belongs in agent prompts. This is the orchestration
  philosophy inherited from the base; relax it deliberately, not by accident.

## Agent CLI specifics

*Internal notes on how the harness spawns each provider's CLI — relevant only if
you're editing the agent-adapter code, NOT instructions for how you (the agent
reading this) should invoke tools. The invariants below are guarded by tests; the
tests are the source of truth.*

- **Models live in one table** — `crates/harness-runner/src/models.rs`. Adding a
  model is a row in `MODELS`; changing a price is a number in `FAMILIES`. Do NOT
  add a model to the editor's provider list, a price arm, or
  `web/src/lib/cost.ts` — all three read this table, and the TypeScript copy
  (`web/src/lib/model-catalog.json`) is **generated**: regenerate with
  `UPDATE_MODEL_CATALOG=1 cargo test -p harness-runner`, which is also the test
  that fails when it goes stale. Prefer a vendor's unversioned alias (`sonnet`)
  to a pinned id where the agent offers one — a pinned id rots.
- **Claude Code CLI** runs headless via `-p` (`--print`): the prompt is the
  *value* of `-p` (`claude -p "<prompt>" --model …`), not a trailing positional —
  else "Input must be provided". Two paths spawn it and must stay in sync:
  `claude.rs` (CodeAgent) and `claude_adapter.rs` (AgentAdapter). Verify with
  `cargo test -p harness-agents`.
- **Pi/Kimi (`omp`)** — `PiAgent` in `crates/harness-runner/src/pi.rs`
  (`build_args` builds the `omp` invocation; `OMP_PLUGIN_DIRS` → `--plugin-dir`).
  omp finds project skills only at and above its working directory, so in a
  multi-repo run each repo's `.agents/skills` / `.claude/skills` reach it
  through a `--config` overlay (`omp_config_overlay`), which also sets
  `mcp.shared: false`. Each step and chat turn gets its own omp daemon folder
  (`OMP_DAEMON_DIR`, `private_daemon_dir`): omp 19's daemon keeps the
  environment and Landlock rules of the process that started it.
  Verify with `cargo test -p harness-runner`.
- **Cursor (`cursor-agent`)** — `CursorAgent` in `crates/harness-runner/src/cursor.rs`
  (`provider: cursor`). Headless: `cursor-agent -p "<prompt>" --output-format json
  --model <id> --force --trust`; the completion is a single `type:"result"` JSON
  object (`result`, `session_id`, `usage.*Tokens`). Auth is `CURSOR_API_KEY`
  (materialized from the `cursor` credential). The binary ships in the image
  (`/opt/cursor-agent`, symlinked onto `PATH`) and is reinstallable at run time
  from Settings → Agents. Its install is unpinned, so its layer carries a
  `CURSOR_REFRESHED` arg — bump it to get a newer CLI into the image, or the
  cache serves whatever was current when the layer was first built. Model ids
  live in `models.rs`, not here. Verify with `cargo test -p harness-runner`.
  Routing for all three lives in `dispatch.rs` (`DispatchAgent`).
- **Agent browser tool** — omp's browser tool needs a Chromium on `PATH`; the
  image installs one plus `fonts-liberation` (without a font package every glyph
  renders as a box, so screenshots are useless). `CHROME_PATH` /
  `PUPPETEER_EXECUTABLE_PATH` point at it and `CHROMIUM_FLAGS` carries
  `--no-sandbox --disable-dev-shm-usage`, which is what a container needs. It is
  ~400 MB of the image — an all-backend install can drop that layer.
  **Claude steps** get the same Chromium through Playwright's MCP server
  (`playwright-mcp`, pinned in the Dockerfile), added to every Claude step's
  `--mcp-config` by `LocalRunner::run_prompt` (`mcp_servers::browser_config`).
  It is hidden on purpose: not a `BUILTIN_SERVERS` entry, never in the MCP
  catalog, and its name is reserved in the registry. Every step with a browser
  gets one shared instruction (`browser_preamble`) to screenshot UI changes into
  `$ARTIFACTS_DIR/screenshots/`; the server keeps that folder after the run
  (`http/run_screenshots.rs`) for `HARNESS_SCREENSHOT_TTL_DAYS`. Do not add
  per-workflow screenshot prose.
- **Step MCP servers (`mcp:`)** — none is built in. Every server is a
  registry row (`harness-persist` `McpServerStore`, secrets in
  `CredentialStore` under `mcp:<name>`), managed by
  `harness-server/src/http/mcp_registry.rs`, and reaches the agent only
  through the **gateway** (`mcp_gateway.rs`, `/api/run/mcp/*`): the server
  holds the credentials and forwards only the step's allowed tools. Do NOT put
  an MCP server's credentials in the run env or an agent-readable config —
  an agent with a shell would then bypass the tool list. Save-time checks read
  the process-wide snapshot `mcp_servers::set_catalog`, refreshed on every
  registry change.
- **Integrations vs MCP servers** — Sentry and Grafana are *integrations*
  (Settings → Integrations), not MCP servers. Their tokens never reach a step:
  scripts read them through run proxies (`/api/run/{grafana,sentry}/*`,
  `http/integrations.rs`, GET-only path allowlists) via `harness grafana` /
  `harness sentry`, and the chat through chat-only harness MCP tools
  (`http/chat_integrations.rs`). Don't add a built-in MCP server; an admin adds
  one under Settings → MCP servers like any other.
- **Several Claude accounts** — the `claude` credential is the first account
  (`~/.claude`); each further one is `claude:<id>` with its own config folder
  `~/.claude-accounts/<id>`, reached through `CLAUDE_CONFIG_DIR`
  (`harness-server` `http/claude_accounts.rs`). With two or more connected, a
  run gets a `harness_runner::ClaudeAccountPool`: `DispatchAgent` pins its
  Claude steps to the account with the most weighted headroom and fails over
  at a usage limit. A code path that starts Claude for a run must go through
  `DispatchAgent`, or it ignores the pool and uses the first account.
- **Several ChatGPT accounts** — each "Connect ChatGPT" sign-in is an account:
  the first is the `codex` credential, each further one `codex:<id>`
  (`harness-server` `http/codex_accounts.rs`). Unlike Claude, the harness does
  not choose between them: omp keeps one `openai-codex` login per ChatGPT
  account and ranks and rotates them itself. A sign-in as an account already
  on record refreshes that row; removing one disables only its login in omp's
  `agent.db`, matched on `accountId` plus email: the seats of one Team
  workspace share an `accountId` (`codex_accounts::Login`).
- **Filesystem confinement** — every step's process (Claude, Pi, Cursor, and
  `bash`/`script` bodies) is confined with Landlock to writing only in its
  workspace, the clones' git dirs, temp, the shared caches and the agents' state
  (`harness_sandbox::step_write_allowlist`). The spawn sites call
  `harness_agents::confine_writes`; a NEW place that spawns a step must too, or
  it runs unconfined. A cache env var added to `caches::DEPS_ENV` must also go
  in `harness_sandbox::WRITABLE_ENV` (a test enforces it). On by default;
  `HARNESS_FS_SANDBOX=off` disables it; a kernel without Landlock v2 runs steps
  unconfined and logs it once, and `HARNESS_FS_SANDBOX=require` makes
  `harness serve` refuse to start there instead. Whether steps are confined is
  `harness_sandbox::fs_guard::status()`, shown on `/health` and Settings →
  General.
- **`harness sandbox`** (`harness_sandbox::exec_sandbox`) is the stricter,
  opt-in one for code a step doesn't trust (an audit target's build): Landlock
  on reads as well as writes, a seccomp filter allowing only Unix and netlink
  sockets and refusing io_uring, an allowlisted environment, rlimits and a timeout. It **fails
  closed** (exit 125) where the kernel can't enforce that; keep it that way, an
  audit reads a refusal as "unverified". `--network` leaves the network on
  and everything else enforced; it is for installing dependencies only, never
  for running the code under check. Everything it does in the child is
  prepared before `fork`, so the `pre_exec` closure only makes system calls.
- **Multi-repo prompts** — in a multi-repo run the workspace root is not a git
  repo, so `LocalRunner::run_prompt` prepends a workspace-layout block to every
  `prompt`/`command`/loop node (`workspace_layout_preamble`, keyed on
  `HARNESS_REPOS`). Do NOT re-add "cd into the folder before git" prose to
  individual workflow prompts — that scattering is what let the rule go missing
  in the first place. Single-repo runs get no block. Verify with
  `cargo test -p harness-runner`.

## Server operation

- NEVER start `harness serve` from within a Claude Code / agent session.
  Start it from a standalone terminal:
  `./target/release/harness serve --transport http --port 9800 --project-root <path>`.
  The reason was that the session's `CLAUDECODE` / `CLAUDE_CODE_*` variables
  reached every spawned `claude` and made it SIGTRAP. `main` now scrubs them
  at startup (`harness_agents::scrub_claude_session_env`), but starting the
  server from inside a session has not been tested since, so the rule stands
  until it has.
- If already running inside an agent session, only stop/kill the server — let
  the user start it manually.

## Worktree usage

- NEVER use `isolation: "worktree"` for tasks that depend on unpushed local
  commits — worktrees check out from remote and miss local changes.
- Before using worktree isolation, check `git log origin/main..HEAD`; if there
  are unpushed commits touching the files you'll modify, work on `main` instead.
- Worktrees are only safe for truly independent tasks on un-modified code.

## Dependencies

- NEVER downgrade dependency versions unless explicitly requested.
- Prefer the standard library over new dependencies.
- Run `cargo audit` before adding security-sensitive crates.

## PR workflow

- Keep PRs focused; squash-merge.
- Do NOT modify the `Cargo.toml` version in feature/fix PRs — version bumps
  happen at release time (prevents conflicts across parallel PRs).
- **Cutting a release:** bump the workspace version, then push a `v<version>`
  tag. `.github/workflows/image.yaml` publishes `1.2.3` / `1.2` / `1` from that
  tag (the bare major only from `1.0.0` on). Every merge to `main` still
  publishes `latest` + `main-<sha>`; `main-<sha>` is the immutable handle
  deployments should pin.
- The `CI Result` status check (see `.github/workflows/ci.yml`) must pass.
- CI uses path-based change detection — only affected crate tests run on PRs.
