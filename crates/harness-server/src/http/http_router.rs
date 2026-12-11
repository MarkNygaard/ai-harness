use axum::{
    middleware,
    routing::{delete, get, patch, post, put},
    Extension, Router,
};
use std::sync::Arc;

use super::{
    auth, auth_routes, billing_routes, categories_routes, chat_routes, credentials_routes,
    finding_routes, github_sso, health_check, identities_routes, invites_routes, library_routes,
    linear_agent, linear_connections, linear_oauth, linear_routes, linear_source_routes,
    mcp_routes, notifications, oidc, password_reset, run_linear_routes, run_s3_routes,
    run_title_routes, runs_routes, schedules_routes, settings_routes, state::AppState,
    system_routes, tokens_routes, users_routes, workflows_routes,
};

pub(super) fn build_router(state: Arc<AppState>) -> Router {
    // Self-contained state for the runs API (attached as an Extension so it
    // doesn't entangle AppState). Echo runs need no real agents; real runs use
    // a registry built from config. Store connects lazily on first use.
    let runs_state = {
        let config = &state.core.server.config;
        let db_url = config.server.database_url.clone();
        let agent_registry = Arc::new(harness_runner::build_agent_registry(
            config,
            harness_core::config::agents::SandboxMode::DangerFullAccess,
        ));
        // Credential-encryption key for UI-entered provider creds. Absent =>
        // the credentials API is disabled (503) and nothing is materialized.
        let secret_key = std::env::var("HARNESS_SECRET_KEY").ok().and_then(|b64| {
            match harness_persist::CredentialStore::key_from_base64(&b64) {
                Ok(k) => Some(k),
                Err(e) => {
                    tracing::warn!("ignoring invalid HARNESS_SECRET_KEY: {e}");
                    None
                }
            }
        });
        Arc::new(
            runs_routes::RunsState::new(
                db_url,
                agent_registry,
                state.core.project_root.clone(),
                secret_key,
                config.server.public_url.clone(),
            )
            .with_api_token(auth::resolve_api_token(&config.server))
            .with_registry_url(config.server.registry_url.clone()),
        )
    };
    // Periodically reap runs whose lease has gone stale (crashed/orphaned), so a
    // lost run doesn't linger as `running`. Live runs heartbeat and are skipped.
    runs_routes::spawn_reaper(runs_state.clone());
    notifications::spawn_pruner(runs_state.clone());
    // Reclaim worktrees left behind by hard kills (normal completion cleans up via
    // RAII); keeps `.worktrees/` from accumulating junk on the server.
    runs_routes::spawn_worktree_sweeper(runs_state.clone());
    // And the chat's read-only code checkouts, once nobody has read one in a day.
    chat_routes::spawn_checkout_sweeper(runs_state.clone());
    // Start scheduled runs as they come due.
    schedules_routes::spawn_scheduler(runs_state.clone());
    // Bound the shared cargo build cache (size-gated) so it can't fill the disk.
    runs_routes::spawn_cache_sweeper(runs_state.clone());
    super::run_screenshots::spawn_sweeper(runs_state.clone());
    // Launch runs that are waiting for a concurrency slot. A finishing run
    // dispatches its own successor; this is the backstop, and the thing that
    // picks the queue back up after a restart.
    runs_routes::spawn_queue_dispatcher(runs_state.clone());
    // Self-host a loopback omp auth-broker so the dashboard's subscription-usage
    // cards work off the local omp creds (skipped if OMP_AUTH_BROKER_URL is set).
    super::usage_routes::spawn_local_broker();
    // Measure subscription effective cost: pair the weekly usage gauge with the
    // tokens spent on each dedicated lane (kimi, codex) to keep their billing
    // profiles' estimated monthly value calibrated.
    crate::billing_calibration::spawn_billing_calibrator(runs_state.clone());
    // Follow the PRs runs opened until they merge or close, for the
    // dashboard's lead-time charts.
    super::pr_tracking::spawn_poller(runs_state.clone());
    // Linear poller (Slice 3a, dry-run): logs which eligible issues each enabled
    // binding WOULD fire — no claim, no transition, no run triggered.
    super::linear_poller::spawn_poller(runs_state.clone());
    // Generate the MCP key now, so `/mcp` is guarded from the first request
    // rather than from whenever someone first opens its settings page.
    super::mcp_key::spawn_ensure(runs_state.clone());
    // Load the MCP server registry, so a workflow saved from the first request
    // on is checked against the servers that exist.
    {
        let rs = runs_state.clone();
        tokio::spawn(async move { super::mcp_registry::sync_catalog(&rs).await });
    }
    // A stored public URL overrides the environment, so a typo is a form field
    // rather than a redeploy.
    super::settings_routes::spawn_load_public_url(runs_state.clone());
    // Announce a one-time setup token while nobody has claimed this install.
    super::accounts::spawn_setup_token(runs_state.clone());
    // Apply agent-CLI updates that were asked for while runs were in flight,
    // as soon as the cluster goes idle — an `npm install` under a live agent
    // can fail the run.
    super::system_routes::spawn_cli_update_watcher(runs_state.clone(), state.core.home_dir.clone());
    Router::new()
        .route("/", get(crate::dashboard::index))
        .route("/overview", get(crate::overview::index))
        .route("/worktrees", get(crate::dashboard::index))
        .route(
            "/assets/{filename}",
            axum::routing::get(crate::assets::serve),
        )
        .route("/favicon.ico", get(crate::dashboard::favicon))
        .route("/health", get(health_check))
        .route("/auth/reset-password", post(password_reset))
        // ── Accounts: claiming the install, and signing in ──────────────────
        // Auth-exempt because they are how you get past the middleware; each
        // authenticates itself (setup token, password, or nothing to protect).
        .route("/api/auth/status", get(auth_routes::status))
        .route("/api/auth/setup", post(auth_routes::setup))
        .route("/api/auth/login", post(auth_routes::login))
        .route("/api/auth/logout", post(auth_routes::logout))
        // ── Who has an account here. Administrator-only, at the route. ──────
        // Your own tokens: what a program authenticates with once there is a
        // login in front of the UI. Scoped to whoever is signed in.
        .route(
            "/api/tokens",
            get(tokens_routes::list_tokens).post(tokens_routes::create_token),
        )
        .route("/api/tokens/{id}", delete(tokens_routes::revoke_token))
        // Your Linear account, linked so mentions and runs from Linear count as
        // you. Scoped to whoever is signed in; the `/api/users` pair is admin.
        .route("/api/me/identities", get(identities_routes::list_mine))
        .route(
            "/api/me/identities/linear/start",
            post(identities_routes::start_linear),
        )
        .route(
            "/api/me/identities/{id}",
            delete(identities_routes::unlink_mine),
        )
        // Your notifications: the inbox, and what you asked to hear about.
        .route("/api/me/notifications", get(notifications::inbox))
        .route("/api/me/notifications/read", post(notifications::mark_read))
        .route("/api/me/notifications/test", post(notifications::send_test))
        .route(
            "/api/me/notification-channels",
            get(notifications::list_channels),
        )
        .route(
            "/api/integrations/slack/manifest",
            get(notifications::slack_manifest),
        )
        .route(
            "/api/me/notification-subscriptions",
            get(notifications::list_subscriptions).post(notifications::subscribe),
        )
        .route(
            "/api/me/notification-subscriptions/{id}",
            delete(notifications::unsubscribe),
        )
        .route(
            "/api/users/{id}/identities",
            get(identities_routes::list_for_user),
        )
        .route(
            "/api/users/{id}/identities/{identity}",
            delete(identities_routes::unlink_for_user),
        )
        // ── The built-in chat. Each route scopes itself to the caller; only
        // choosing its agent is administrator-only (in the handler). ──────────
        .route(
            "/api/chat/settings",
            get(chat_routes::get_settings).put(chat_routes::put_settings),
        )
        .route(
            "/api/chat/conversations",
            get(chat_routes::list_conversations).post(chat_routes::create_conversation),
        )
        .route(
            "/api/chat/conversations/{id}",
            get(chat_routes::get_conversation).delete(chat_routes::delete_conversation),
        )
        .route(
            "/api/chat/conversations/{id}/messages",
            post(chat_routes::post_message),
        )
        .route("/api/chat/actions/{id}", post(chat_routes::resolve_action))
        // ── Scheduled runs. Reading is open; changing is administrator-only
        // (in the handlers). ────────────────────────────────────────────────
        .route(
            "/api/schedules",
            get(schedules_routes::list_schedules).post(schedules_routes::create_schedule),
        )
        .route(
            "/api/schedules/preview",
            post(schedules_routes::preview_schedule),
        )
        .route(
            "/api/schedules/{id}",
            get(schedules_routes::get_schedule)
                .put(schedules_routes::update_schedule)
                .delete(schedules_routes::delete_schedule),
        )
        .route(
            "/api/schedules/{id}/run",
            post(schedules_routes::run_schedule_now),
        )
        // ── How the harness itself is configured. Administrator-only. ──────
        .route(
            "/api/settings/general",
            get(settings_routes::general).put(settings_routes::set_general),
        )
        .route(
            "/api/settings/mail",
            get(settings_routes::mail_settings).put(settings_routes::set_mail),
        )
        .route("/api/settings/mail/test", post(settings_routes::test_mail))
        // ── Signing in with an identity provider ───────────────────────────
        .route(
            "/api/settings/sso",
            get(oidc::describe).put(oidc::configure),
        )
        .route("/api/settings/sso/test", post(oidc::test_sso))
        .route("/api/auth/oidc/start", get(oidc::start))
        // What the sign-in page may know before anyone has signed in.
        .route("/api/auth/oidc/status", get(oidc::public_status))
        .route(oidc::CALLBACK_PATH, get(oidc::callback))
        // ── The same, for GitHub: OAuth2 with no ID token, and organisation
        // membership as the allowlist.
        .route(
            "/api/settings/sso/github",
            get(github_sso::describe).put(github_sso::configure),
        )
        .route(
            "/api/settings/sso/github/test",
            post(github_sso::test_github),
        )
        .route("/api/auth/github/start", get(github_sso::start))
        .route("/api/auth/github/status", get(github_sso::public_status))
        .route(github_sso::CALLBACK_PATH, get(github_sso::callback))
        // ── Invitations, and the links that redeem them ────────────────────
        .route(
            "/api/invites",
            get(invites_routes::list_invites).post(invites_routes::create_invite),
        )
        .route("/api/invites/{id}", delete(invites_routes::revoke_invite))
        // Redeeming is public: whoever holds the link has not signed in yet.
        .route(
            "/api/invites/token/{token}",
            get(invites_routes::describe_invite).post(invites_routes::accept_invite),
        )
        .route("/api/users", get(users_routes::list_users))
        .route("/api/users/{id}/role", put(users_routes::set_role))
        .route("/api/users/{id}/disabled", put(users_routes::set_disabled))
        .route(
            "/api/users/{id}",
            put(users_routes::set_profile).delete(users_routes::delete_user),
        )
        // ── System: agent-CLI version + in-app update ───────────────────────
        .route("/api/system/providers", get(system_routes::providers))
        // What the update queue is doing: runs in flight, an install underway,
        // what is waiting for the cluster to go idle, and what it last did.
        .route(
            "/api/system/cli-update",
            get(system_routes::cli_update_status),
        )
        .route(
            "/api/system/cli-update/{provider}",
            post(system_routes::cli_update).delete(system_routes::cli_update_cancel),
        )
        // Kept so a browser still holding the previous bundle keeps working
        // through the window where the server has deployed and the UI has not.
        .route(
            "/api/system/claude-update",
            post(system_routes::claude_update),
        )
        // ── Runs API (harness-dag execution model) ──────────────────────────
        // Under /api so the SPA can own `/runs/{id}` as a client route.
        .route(
            "/api/runs",
            post(runs_routes::create_run).get(runs_routes::list_runs),
        )
        .route("/api/runs/summary", get(runs_routes::runs_daily_summary))
        // A/B pairing: start both arms, and list a workflow's model pairs for the
        // swap picker. Static segments — matchit prefers these over `{id}` below.
        .route("/api/runs/pair", post(runs_routes::create_run_pair))
        .route("/api/runs/pair/{pair_id}", get(runs_routes::get_run_pair))
        .route(
            "/api/runs/pair/{pair_id}/judge",
            post(runs_routes::judge_run_pair),
        )
        .route(
            "/api/runs/workflow-models",
            get(runs_routes::list_workflow_models),
        )
        .route(
            "/api/runs/{id}",
            get(runs_routes::get_run).delete(runs_routes::delete_run),
        )
        .route("/api/runs/{id}/cancel", post(runs_routes::cancel_run))
        .route("/api/runs/{id}/rerun", post(runs_routes::rerun_run))
        .route("/api/runs/{id}/stream", get(runs_routes::stream_run))
        .route(
            "/api/runs/{id}/activity",
            get(runs_routes::get_run_activity),
        )
        // Screenshots the run's agents took of the UI it changed, kept for
        // `HARNESS_SCREENSHOT_TTL_DAYS`.
        .route(
            "/api/runs/{id}/screenshots",
            get(super::run_screenshots::list_screenshots),
        )
        .route(
            "/api/runs/{id}/screenshots/{file}",
            get(super::run_screenshots::get_screenshot),
        )
        // ── Report per-finding triage state (built / issued / ignored) ───────
        // One unified store, served at the generic `/findings` for every report
        // (GEO, review, and any `ui.report` workflow).
        .route(
            "/api/runs/{id}/findings",
            get(finding_routes::list_findings)
                .put(finding_routes::set_finding)
                .delete(finding_routes::clear_finding),
        )
        .route(
            "/api/runs/{id}/findings/batch",
            post(finding_routes::batch_findings),
        )
        // ── Scorers: grades recorded by scorer nodes, across runs ───────────
        .route("/api/scorers", get(super::scorer_routes::list_scorers))
        .route("/api/scorers/{name}", get(super::scorer_routes::get_scorer))
        // ── Cluster-hosted MCP endpoint (JSON-RPC over HTTP; no local binary) ─
        // Authoring + run control for editors via `{ "type": "http", "url":
        // ".../mcp" }`. Behind the global bearer-token middleware.
        .route("/mcp", post(mcp_routes::handle_mcp))
        // How an editor is told to connect: the endpoint, the key, and the
        // snippet to paste. Behind the normal middleware, unlike `/mcp` itself.
        .route(
            "/api/mcp/connection",
            get(mcp_routes::connection).post(mcp_routes::regenerate_connection),
        )
        // ── Linear read-only discovery (Phase 8, Slice 1) ───────────────────
        .route(
            "/api/projects/{project}/linear/discovery",
            get(linear_routes::discovery),
        )
        .route(
            "/api/projects/{project}/linear/teams/{team}/projects",
            get(linear_routes::team_projects),
        )
        .route(
            "/api/projects/{project}/linear/preview",
            get(linear_routes::preview),
        )
        // ── Linear connections — one per connected workspace. A project
        // resolves to one; with a single connection nothing needs configuring.
        .route(
            "/api/linear/connections",
            get(linear_connections::list_connections).post(linear_connections::create_connection),
        )
        .route(
            "/api/linear/connections/{id}",
            delete(linear_connections::delete_connection),
        )
        .route(
            "/api/projects/{project}/linear-connection",
            put(linear_connections::set_project_connection),
        )
        // ── Linear OAuth (`actor=app`) — writes attributed to the app, not to
        // the person whose personal API key was pasted. One install per
        // connected workspace, managed on the Credentials page; the routes take
        // `?connection=<id>`. `start` returns the authorization URL as JSON (a
        // bearer-authenticated fetch); the callback is a browser redirect and is
        // auth-exempt, guarded by its `state` nonce.
        .route("/api/linear/oauth/start", get(linear_oauth::start))
        .route("/api/linear/oauth/status", get(linear_oauth::status))
        .route(
            "/api/linear/oauth/disconnect",
            post(linear_oauth::disconnect),
        )
        .route(linear_oauth::CALLBACK_PATH, get(linear_oauth::callback))
        // Agent sessions: delegating an issue to the app (or @-mentioning it)
        // posts here. Auth-exempt, verified by its `Linear-Signature` HMAC.
        .route(linear_oauth::WEBHOOK_PATH, post(linear_agent::webhook))
        // ── Step categories (global registry for overview grouping/colour) ──
        .route("/api/categories", get(categories_routes::list_categories))
        .route(
            "/api/categories/{id}",
            axum::routing::put(categories_routes::save_category)
                .delete(categories_routes::delete_category),
        )
        // ── Billing profiles (effective vs notional cost per model lane) ────
        .route(
            "/api/billing-profiles",
            get(billing_routes::list_billing_profiles),
        )
        .route(
            "/api/billing-profiles/{lane}",
            axum::routing::put(billing_routes::save_billing_profile)
                .delete(billing_routes::delete_billing_profile),
        )
        // ── The workflow library ────────────────────────────────────────────
        // Browsing is proxied rather than done from the browser: the listing is
        // only useful once it says which entries are installed here, and only
        // the server knows that.
        .route("/api/library", get(library_routes::list))
        .route("/api/library/publisher", get(library_routes::who_publishes))
        .route("/api/library/publish", post(library_routes::publish))
        .route("/api/library/{slug}/install", post(library_routes::install))
        .route("/api/library/{slug}", delete(library_routes::uninstall))
        // Amending and withdrawing an entry this harness published. Keyed on
        // the local workflow name rather than the slug, which is what the
        // editor knows and what proves the entry is ours to change. A static
        // first segment keeps these clear of `/api/library/{slug}`.
        .route(
            "/api/library/published/{name}",
            patch(library_routes::amend).delete(library_routes::unpublish),
        )
        // Getting a publisher token without asking an operator. Admin-only:
        // both ends of this write the credential store.
        .route("/api/library/enroll", post(library_routes::enroll_start))
        .route(
            "/api/library/enroll/poll",
            post(library_routes::enroll_poll),
        )
        // ── Workflow authoring API (visual editor + MCP) ────────────────────
        .route("/api/authoring/catalog", get(workflows_routes::get_catalog))
        .route("/api/authoring/steps", post(workflows_routes::save_step))
        .route(
            "/api/authoring/steps/{id}",
            delete(workflows_routes::delete_step),
        )
        .route(
            "/api/authoring/workflows",
            get(workflows_routes::list_workflows).post(workflows_routes::save_workflow),
        )
        .route(
            "/api/authoring/workflows/{name}",
            get(workflows_routes::get_workflow).delete(workflows_routes::delete_workflow),
        )
        .route(
            "/api/authoring/workflows/{name}/versions",
            get(workflows_routes::list_versions),
        )
        .route(
            "/api/authoring/workflows/{name}/versions/{id}",
            get(workflows_routes::get_version),
        )
        .route(
            "/api/authoring/workflows/{name}/versions/{id}/restore",
            post(workflows_routes::restore_version),
        )
        .route("/api/authoring/trash", get(workflows_routes::list_trash))
        .route(
            "/api/authoring/trash/{id}/restore",
            post(workflows_routes::restore_workflow),
        )
        .route(
            "/api/authoring/validate",
            post(workflows_routes::validate_workflow),
        )
        .route(
            "/api/authoring/create",
            post(workflows_routes::create_workflow),
        )
        .route("/api/authoring/set-node", post(workflows_routes::set_node))
        .route("/api/authoring/set-ui", post(workflows_routes::set_ui))
        .route(
            "/api/authoring/remove-node",
            post(workflows_routes::remove_node),
        )
        .route(
            "/api/authoring/connect",
            post(workflows_routes::connect_nodes),
        )
        // ── Linear trigger binding (per project+workflow; persist only) ─────
        .route(
            "/api/projects/{project}/linear-source",
            get(linear_source_routes::get_source)
                .put(linear_source_routes::put_source)
                .delete(linear_source_routes::delete_source),
        )
        .route(
            "/api/projects/{project}/linear-sources",
            get(linear_source_routes::list_sources),
        )
        // Every project's bindings in one response, for the Triggers page.
        // Not under `/api/projects/…` because it is not scoped to one.
        .route(
            "/api/linear-sources",
            get(linear_source_routes::list_all_sources),
        )
        // ── Triggers (the Triggers page's model) ────────────────────────────
        // Static segments before `{id}`, so `system` isn't read as an id.
        .route(
            "/api/triggers/system",
            get(super::triggers_routes::get_system).put(super::triggers_routes::put_system),
        )
        .route(
            "/api/triggers/checks",
            get(super::triggers_routes::list_trigger_checks),
        )
        .route(
            "/api/triggers",
            get(super::triggers_routes::list_triggers).post(super::triggers_routes::create_trigger),
        )
        .route(
            "/api/triggers/{id}",
            get(super::triggers_routes::get_trigger)
                .put(super::triggers_routes::update_trigger)
                .delete(super::triggers_routes::delete_trigger),
        )
        .route(
            "/api/triggers/{id}/secret",
            post(super::triggers_routes::rotate_trigger_secret),
        )
        // A webhook trigger's delivery: auth-exempt, authenticated by the
        // trigger's own secret (see `auth::is_public_path`).
        .route(
            "/api/hooks/{id}",
            post(super::triggers_routes::receive_hook),
        )
        // ── Dashboard ───────────────────────────────────────────────────────
        .route(
            "/api/dashboard/metrics",
            get(super::dashboard_routes::metrics),
        )
        // ── Improvements ────────────────────────────────────────────────────
        .route("/api/improvements", get(super::improvements_routes::list))
        .route(
            "/api/improvements/review",
            post(super::improvements_routes::review_now),
        )
        .route(
            "/api/improvements/suggestions/{id}",
            put(super::improvements_routes::update_suggestion),
        )
        .route(
            "/api/improvements/suggestions/{id}/apply",
            post(super::improvements_routes::apply_suggestion),
        )
        // What a review's run reads; authenticated by that run's grant.
        .route(
            "/api/run/improvements/evidence",
            get(super::improvements_routes::get_evidence),
        )
        .route(
            "/api/projects/{project}/linear-check",
            get(linear_source_routes::check_sources),
        )
        .route(
            "/api/projects/{project}/linear-issues",
            post(linear_source_routes::create_issue),
        )
        // ── What a workflow run may ask of Linear ───────────────────────────
        // Authenticated by the run's own grant, not by a session or an API
        // token: a run holds a capability scoped to one project, never a
        // credential. See `run_grants`.
        .route("/api/run/s3/upload-url", post(run_s3_routes::upload_url))
        // Grafana and Sentry reads for `bash`/`script` steps; the tokens
        // stay here (see `integrations`).
        .route(
            "/api/run/grafana/{*path}",
            get(super::integrations::grafana_get),
        )
        .route(
            "/api/run/sentry/{*path}",
            get(super::integrations::sentry_get),
        )
        .route("/api/run/title", post(run_title_routes::set_title))
        .route("/api/run/failures", post(super::run_failures::failures))
        .route("/api/run/linear/issue", post(run_linear_routes::issue))
        .route(
            "/api/run/linear/comments",
            post(run_linear_routes::comments),
        )
        .route(
            "/api/run/linear/children",
            post(run_linear_routes::children),
        )
        .route(
            "/api/run/linear/sub-issue",
            post(run_linear_routes::sub_issue),
        )
        .route(
            "/api/run/linear/create-issue",
            post(run_linear_routes::create_issue),
        )
        .route("/api/run/linear/state", post(run_linear_routes::move_state))
        .route("/api/run/linear/update", post(run_linear_routes::update))
        .route("/api/run/linear/assign", post(run_linear_routes::assign))
        .route("/api/run/linear/comment", post(run_linear_routes::comment))
        .route("/api/run/linear/issues", post(run_linear_routes::issues))
        .route("/api/run/linear/labels", post(run_linear_routes::labels))
        .route("/api/run/linear/release", post(run_linear_routes::release))
        .route(
            "/api/run/linear/epic-review-state",
            post(run_linear_routes::epic_review_state),
        )
        .route(
            "/api/run/linear/ready-state",
            post(run_linear_routes::ready_state),
        )
        // ── Provider credentials (UI-managed, encrypted at rest) ────────────
        .route(
            "/api/credentials",
            get(credentials_routes::list_credentials),
        )
        // Subscription usage (weekly + rolling windows) for the dashboard.
        .route("/api/usage", get(super::usage_routes::get_usage))
        .route(
            "/api/credentials/{provider}",
            axum::routing::put(credentials_routes::set_credential)
                .delete(credentials_routes::delete_credential),
        )
        // Several Claude subscriptions: list, add, rename / set a plan size,
        // remove. Each one's credential is pasted under `claude:<id>` above.
        .route(
            "/api/claude-accounts",
            get(super::claude_accounts::list_accounts).post(super::claude_accounts::create_account),
        )
        .route(
            "/api/claude-accounts/{id}",
            axum::routing::patch(super::claude_accounts::update_account)
                .delete(super::claude_accounts::delete_account),
        )
        // Several ChatGPT subscriptions: list, rename, remove. Each is added
        // by signing in through "Connect ChatGPT" below.
        .route(
            "/api/codex-accounts",
            get(super::codex_accounts::list_accounts),
        )
        .route(
            "/api/codex-accounts/{id}",
            axum::routing::patch(super::codex_accounts::update_account)
                .delete(super::codex_accounts::delete_account),
        )
        // Per-project credential overrides (linear / github only).
        .route(
            "/api/projects/{project}/credentials",
            get(credentials_routes::list_project_credentials),
        )
        .route(
            "/api/projects/{project}/credentials/{provider}",
            axum::routing::put(credentials_routes::set_project_credential)
                .delete(credentials_routes::delete_project_credential),
        )
        // Per-project build environment variables (injected into runs + .env.local).
        .route(
            "/api/projects/{project}/env",
            get(credentials_routes::list_project_env)
                .put(credentials_routes::set_project_env)
                .delete(credentials_routes::delete_project_env),
        )
        // ── Connect Kimi (OAuth device flow, server-side) ───────────────────
        .route(
            "/api/credentials/kimi/connect/start",
            post(super::kimi_routes::connect_start),
        )
        .route(
            "/api/credentials/kimi/connect/poll",
            post(super::kimi_routes::connect_poll),
        )
        // ── Connect ChatGPT (OAuth PKCE flow, server-side; backs omp) ───────
        .route(
            "/api/credentials/codex/connect/start",
            post(super::codex_routes::connect_start),
        )
        .route(
            "/api/credentials/codex/connect/complete",
            post(super::codex_routes::connect_complete),
        )
        // ── Project registry (scopes runs to a git repo) ────────────────────
        .route(
            "/api/projects",
            get(super::projects_routes::list_projects)
                .post(super::projects_routes::register_project),
        )
        .route(
            "/api/projects/{name}",
            get(super::projects_routes::get_project).delete(super::projects_routes::delete_project),
        )
        // ── The bin for deleted projects and Linear bindings ───────────────
        .route("/api/trash", get(super::projects_routes::list_trash))
        .route(
            "/api/trash/{id}/restore",
            post(super::projects_routes::restore_trash),
        )
        .route(
            "/api/projects/{name}/facts",
            get(super::facts_routes::list).post(super::facts_routes::add),
        )
        .route(
            "/api/projects/{name}/facts/{id}",
            put(super::facts_routes::update).delete(super::facts_routes::remove),
        )
        .route(
            "/api/run/facts/evidence",
            get(super::facts_routes::get_evidence),
        )
        .route("/api/run/guard", get(super::loop_guard::get_guard))
        // ── MCP servers: the registry, and the gateway steps reach them by ──
        .route(
            "/api/mcp-servers",
            get(super::mcp_registry::list).post(super::mcp_registry::create),
        )
        .route(
            "/api/mcp-servers/oauth/callback",
            get(super::mcp_registry::oauth_callback),
        )
        .route(
            "/api/mcp-servers/{name}",
            put(super::mcp_registry::update).delete(super::mcp_registry::remove),
        )
        .route(
            "/api/mcp-servers/{name}/tools",
            put(super::mcp_registry::set_tools),
        )
        .route(
            "/api/mcp-servers/{name}/refresh",
            post(super::mcp_registry::refresh),
        )
        .route(
            "/api/mcp-servers/{name}/oauth/start",
            post(super::mcp_registry::oauth_start),
        )
        .route(
            "/api/mcp-servers/{name}/oauth/disconnect",
            post(super::mcp_registry::oauth_disconnect),
        )
        .route(
            "/api/run/mcp/session",
            post(super::mcp_gateway::open_session).delete(super::mcp_gateway::close_session),
        )
        .route("/api/run/mcp/{server}", post(super::mcp_gateway::handle))
        .route(
            "/api/projects/{name}/cache-size",
            get(super::projects_routes::get_cache_size),
        )
        .route(
            "/api/projects/{name}/cache-cap",
            post(super::projects_routes::set_cache_cap).put(super::projects_routes::set_cache_cap),
        )
        .route(
            "/api/projects/{name}/cache/clear",
            post(super::projects_routes::clear_cache),
        )
        .route(
            "/api/projects/{name}/cache/sweep",
            post(super::projects_routes::sweep_cache),
        )
        // SPA fallback: serve the React shell for client-side routes
        // (`/runs/{id}`, `/editor`, …) so deep links / refreshes work.
        .fallback(crate::dashboard::spa_fallback)
        .layer(Extension(runs_state))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::api_auth_middleware,
        ))
        .with_state(state)
}
