//! **Cluster-hosted MCP endpoint** — a single `POST /mcp` route that speaks
//! JSON-RPC 2.0 (the MCP "Streamable HTTP" transport) so an editor (Claude Code,
//! …) can drive the harness over HTTP **with no local binary**: its `.mcp.json`
//! is just `{ "type": "http", "url": ".../mcp", "headers": { Authorization } }`.
//!
//! It exposes the same authoring tools as the stdio MCP **plus** run control —
//! all tools are project-scoped (`project` argument) and dispatch in-process to
//! the existing logic:
//!
//! - `run_trigger` / `run_list` / `run_status` → [`super::runs_routes`]
//! - `workflow_*` → [`harness_runner::authoring`] (same core as the web editor)
//!
//! **Auth is this route's own.** `/mcp` is exempt from the global bearer-token
//! middleware, because an editor holding only the MCP key would otherwise be
//! turned away by a middleware that knows nothing about that key. Instead every
//! call goes through [`super::mcp_key::authorized`], which accepts the MCP key
//! or the legacy shared token — the same two-layer arrangement `/ws` already
//! uses, and for the same reason.

use std::sync::Arc;

use axum::extract::Extension;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use harness_runner::authoring;
use serde_json::{json, Value};

use super::runs_routes::{
    resolve_workflow_models, start_run, start_run_pair, CreateRunPairRequest, CreateRunRequest,
    ModelRef, RunsState,
};
use super::{mcp_key, mcp_skills};

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
const JSONRPC_METHOD_NOT_FOUND: i32 = -32601;

/// `POST /mcp` — handle one JSON-RPC request (or a batch array). Notifications
/// (no `id`) produce no response; a request with an `id` produces one.
pub async fn handle_mcp(
    Extension(state): Extension<Arc<RunsState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    // A built-in chat turn calls in with a token minted for that turn. It
    // authenticates the call and names the person whose chat it is, so what the
    // agent does is attributed to them — and held for their confirmation where
    // it should be — rather than to the shared key.
    let chat = super::chat_routes::caller_for(&headers);
    // Whose token this is, if it is a personal one. The shared MCP key belongs
    // to nobody in particular, so a run it starts is attributed to nobody.
    let actor = match &chat {
        Some(c) => c.trigger(),
        None => {
            super::runs_routes::TriggerInfo::from_caller(
                &state,
                &headers,
                super::runs_routes::SOURCE_MCP,
            )
            .await
        }
    };
    if chat.is_none() && !mcp_key::authorized(&state, &headers).await {
        // A plain 401 rather than a JSON-RPC error: the caller never got as far
        // as a session, and MCP clients surface the HTTP status.
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "error": "missing or invalid MCP key — copy the connection snippet from \
                          Settings → Editor connection"
            })),
        )
            .into_response();
    }
    if let Some(batch) = body.as_array() {
        // Batches predate the stateless protocol, which has none; the status
        // of a single reply does not apply to the array.
        let mut out = Vec::new();
        for req in batch {
            if let (_, Some(resp)) = handle_one(&state, &actor, chat.as_ref(), &headers, req).await
            {
                out.push(resp);
            }
        }
        if out.is_empty() {
            return StatusCode::ACCEPTED.into_response();
        }
        return Json(Value::Array(out)).into_response();
    }
    match handle_one(&state, &actor, chat.as_ref(), &headers, &body).await {
        (status, Some(resp)) => (status, Json(resp)).into_response(),
        (_, None) => StatusCode::ACCEPTED.into_response(),
    }
}

/// The stateless protocol revision this server speaks besides the
/// `initialize` one. A request says it speaks it by carrying
/// `params._meta["io.modelcontextprotocol/protocolVersion"]`; there is no
/// handshake and no session.
const MODERN_PROTOCOL_VERSION: &str = "2026-07-28";
const META_PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";

/// Errors the stateless revision defines. Each is sent with HTTP 400.
const HEADER_MISMATCH: i32 = -32020;
const UNSUPPORTED_PROTOCOL_VERSION: i32 = -32022;

/// How long a client may reuse a listing. The lists only change on a
/// deploy; `private` because every call here is authenticated.
const CACHE_TTL_MS: u64 = 5 * 60 * 1000;
/// Results that carry `ttlMs` and `cacheScope` in the stateless revision.
const CACHEABLE: &[&str] = &[
    "server/discover",
    "tools/list",
    "prompts/list",
    "resources/list",
    "resources/read",
    "skills/list",
    "skills/get",
];

/// Shown to the model on connect, in either protocol.
const INSTRUCTIONS: &str = "Runs and workflows on an ai-harness server. Two skills explain the \
    tools: `author-workflows` for writing or changing a workflow, and `diagnose-runs` for \
    finding out what happened in a run. Read the matching one before a non-trivial task.";

/// Which protocol a request speaks, or the error that refuses it.
///
/// A request without the per-request protocol `_meta` is the `initialize`
/// protocol, as every client before 2026-07-28 sends it. One with it must name
/// the revision this server speaks and carry the client's capabilities; the
/// optional `MCP-Protocol-Version` and `Mcp-Method` headers must agree with the
/// body when present. A modern client tells this server from an older one by
/// these errors, so they are only ever sent to a request that asked to be
/// modern.
fn request_era(
    method: &str,
    params: &Value,
    headers: &HeaderMap,
) -> Result<bool, (StatusCode, i32, String, Option<Value>)> {
    let meta = params.get("_meta");
    let Some(requested) = meta.and_then(|m| m.get(META_PROTOCOL_VERSION)) else {
        if method == "server/discover" {
            return Err((
                StatusCode::BAD_REQUEST,
                mcp_skills::INVALID_PARAMS,
                format!("server/discover needs `_meta[\"{META_PROTOCOL_VERSION}\"]`"),
                None,
            ));
        }
        return Ok(false);
    };
    let requested = requested.as_str().unwrap_or_default();
    if requested != MODERN_PROTOCOL_VERSION {
        return Err((
            StatusCode::BAD_REQUEST,
            UNSUPPORTED_PROTOCOL_VERSION,
            "Unsupported protocol version".into(),
            Some(json!({ "supported": [MODERN_PROTOCOL_VERSION], "requested": requested })),
        ));
    }
    if meta.and_then(|m| m.get(META_CLIENT_CAPABILITIES)).is_none() {
        return Err((
            StatusCode::BAD_REQUEST,
            mcp_skills::INVALID_PARAMS,
            format!("`_meta[\"{META_CLIENT_CAPABILITIES}\"]` is required"),
            None,
        ));
    }
    for (header, expected) in [("mcp-protocol-version", requested), ("mcp-method", method)] {
        if let Some(value) = headers.get(header).and_then(|v| v.to_str().ok()) {
            if value != expected {
                return Err((
                    StatusCode::BAD_REQUEST,
                    HEADER_MISMATCH,
                    format!(
                        "Header mismatch: {header} header value '{value}' does not match body value '{expected}'"
                    ),
                    None,
                ));
            }
        }
    }
    Ok(true)
}

fn server_info() -> Value {
    json!({ "name": "harness", "version": env!("CARGO_PKG_VERSION") })
}

async fn handle_one(
    state: &Arc<RunsState>,
    actor: &super::runs_routes::TriggerInfo,
    chat: Option<&super::chat_routes::ChatCaller>,
    headers: &HeaderMap,
    req: &Value,
) -> (StatusCode, Option<Value>) {
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

    let modern = match request_era(method, &params, headers) {
        Ok(modern) => modern,
        Err((status, code, message, data)) => {
            return (status, error_with_data(id, code, message, data));
        }
    };
    // Any notification (initialized, cancelled, …) — no reply.
    if method.starts_with("notifications/") {
        return (StatusCode::ACCEPTED, None);
    }

    let outcome = if method == "tools/call" {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        Ok(match chat {
            // Starting a run or deleting something must not happen on the
            // model's say-so: park it for the person to confirm.
            Some(c) if NEEDS_CONFIRMATION.contains(&name.as_str()) => {
                super::chat_routes::hold_for_confirmation(state, c, &name, &args).await
            }
            // Grafana and Sentry reads, for the chat only.
            Some(c) if super::chat_integrations::TOOL_NAMES.contains(&name.as_str()) => {
                super::chat_integrations::call(state, c, &name, &args).await
            }
            _ => call_tool(state, actor, &name, &args).await,
        })
    } else if method == "tools/list" && chat.is_some() {
        let mut tools = mcp_tools();
        tools.extend(super::chat_integrations::tool_defs());
        Ok(json!({ "tools": tools }))
    } else {
        reply_to(method, &params, modern)
    };
    finish(id, method, modern, outcome)
}

/// Every method but `tools/call`, which needs the server's state.
fn reply_to(method: &str, params: &Value, modern: bool) -> Result<Value, (i32, String)> {
    match method {
        // `initialize` selects the older, session-style protocol.
        "initialize" if !modern => {
            // Echo the client's requested protocol version when present.
            let pv = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(MCP_PROTOCOL_VERSION)
                .to_string();
            Ok(json!({
                "protocolVersion": pv,
                "capabilities": {
                    "tools": { "listChanged": false },
                    "prompts": { "listChanged": false },
                    "resources": { "listChanged": false },
                },
                "serverInfo": server_info(),
                "instructions": INSTRUCTIONS,
            }))
        }
        "server/discover" if modern => Ok(json!({
            "supportedVersions": [MODERN_PROTOCOL_VERSION],
            "capabilities": {
                "tools": {},
                "prompts": {},
                "resources": {},
                "extensions": { (mcp_skills::SKILLS_EXTENSION): {} },
            },
            "instructions": INSTRUCTIONS,
            "_meta": { (META_SERVER_INFO): server_info() },
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": mcp_tools() })),
        "prompts/list" => Ok(mcp_skills::prompts_list()),
        "prompts/get" => mcp_skills::prompts_get(params),
        "resources/list" => Ok(mcp_skills::resources_list()),
        "resources/read" => mcp_skills::resources_read(params),
        // Clients only ask for skills over the stateless protocol.
        "skills/list" if modern => Ok(mcp_skills::skills_list()),
        "skills/get" if modern => mcp_skills::skills_get(params),
        other => Err((
            JSONRPC_METHOD_NOT_FOUND,
            format!("method not found: {other}"),
        )),
    }
}

/// Wrap a method's outcome in its JSON-RPC reply and HTTP status. A modern
/// result says it is complete and, for a listing, how long it may be reused.
fn finish(
    id: Option<Value>,
    method: &str,
    modern: bool,
    outcome: Result<Value, (i32, String)>,
) -> (StatusCode, Option<Value>) {
    match outcome {
        Ok(mut result) => {
            if modern {
                result["resultType"] = json!("complete");
                if CACHEABLE.contains(&method) {
                    result["ttlMs"] = json!(CACHE_TTL_MS);
                    result["cacheScope"] = json!("private");
                }
            }
            (StatusCode::OK, success(id, result))
        }
        Err((code, message)) => {
            // The stateless revision answers an unknown method with a 404.
            let status = if modern && code == JSONRPC_METHOD_NOT_FOUND {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::OK
            };
            (status, error(id, code, message))
        }
    }
}

/// Echo the workflow's state after a successful authoring change, and note who
/// made it.
///
/// The recording lives here for the same reason it lives in the HTTP layer's
/// `mutation_result`: every node-level tool ends up here, so a tool added later
/// cannot quietly forget to say who edited the workflow.
async fn state_after(
    state: &Arc<RunsState>,
    actor: &super::runs_routes::TriggerInfo,
    name: &str,
    msg: String,
) -> Value {
    super::workflows_routes::record_edit_as(
        state,
        name,
        actor.user_id.as_deref(),
        actor.actor.as_deref(),
        if actor.source.as_deref() == Some(super::runs_routes::SOURCE_CHAT) {
            super::workflows_routes::EDIT_SOURCE_CHAT
        } else {
            super::workflows_routes::EDIT_SOURCE_MCP
        },
    )
    .await;
    match authoring::get_workflow(&state.project_root, name) {
        Ok(src) => to_result(msg, &authoring::validate_workflow(&src.yaml)),
        Err(e) => tool_error(e),
    }
}

pub(crate) async fn call_tool(
    state: &Arc<RunsState>,
    actor: &super::runs_routes::TriggerInfo,
    name: &str,
    args: &Value,
) -> Value {
    let s = |k: &str| {
        args.get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let i = |k: &str, default: i64| args.get(k).and_then(Value::as_i64).unwrap_or(default);

    match name {
        // ── Run control ─────────────────────────────────────────────────────
        "run_trigger" => {
            let req = CreateRunRequest {
                inputs: args
                    .get("inputs")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default(),
                trigger_id: None,
                // An editor triggering a run is not acting on a Linear issue.
                issue_id: None,
                triggered_by: actor.user_id.clone(),
                trigger_source: actor.source.clone(),
                trigger_actor: actor.actor.clone(),
                workflow: s("workflow"),
                title: args
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                description: s("description"),
                args: String::new(),
                // A trigger from an editor means "actually run it" unless told not to.
                real: args.get("real").and_then(Value::as_bool).unwrap_or(true),
                base_branch: args
                    .get("base_branch")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                project: Some(s("project")),
                swap_from: None,
                swap_to: None,
                ab_pair_id: None,
                ab_arm: None,
                ab_label: None,
            };
            match start_run(state, req).await {
                Ok(run_id) => to_result(
                    format!("run started: {run_id}"),
                    &json!({ "run_id": run_id }),
                ),
                Err((_status, msg)) => tool_error(msg),
            }
        }
        // ── Reading and diagnosing what triggers a run ────────────────────
        "linear_states" => {
            let project = s("project");
            if project.is_empty() {
                return tool_error("`project` is required");
            }
            match linear_states(state, &project).await {
                Ok(teams) => to_result(
                    format!("{} team(s)", teams.as_array().map_or(0, Vec::len)),
                    &json!({ "teams": teams }),
                ),
                Err(e) => tool_error(e),
            }
        }
        "linear_bindings" => {
            let project = s("project");
            if project.is_empty() {
                return tool_error("`project` is required");
            }
            match linear_bindings(state, &project).await {
                Ok(rows) => to_result(
                    format!("{} binding(s)", rows.len()),
                    &json!({ "bindings": rows }),
                ),
                Err(e) => tool_error(e),
            }
        }
        "linear_request_changes" => {
            let (project, issue, target) = (s("project"), s("issue"), s("state"));
            if project.is_empty() || issue.is_empty() || target.is_empty() {
                return tool_error("`project`, `issue` and `state` are required");
            }
            if !is_issue_identifier(&issue) {
                return tool_error(format!("`{issue}` is not an issue identifier like ECOM-44"));
            }
            let requester = actor.actor.as_deref().unwrap_or_default();
            match super::request_changes::request_changes(
                state,
                requester,
                &project,
                &issue,
                &target,
                &s("changes"),
            )
            .await
            {
                Ok(summary) => to_result(summary.clone(), &json!({ "summary": summary })),
                Err(e) => tool_error(e),
            }
        }
        "linear_check" => {
            let project = s("project");
            if project.is_empty() {
                return tool_error("`project` is required");
            }
            match super::linear_diagnose::check_project(state, &project).await {
                Ok(findings) => {
                    // Lead with the count that decides whether anything needs
                    // doing, so a caller that only reads the summary is not
                    // misled by a report full of `ok` lines.
                    let errors = findings
                        .iter()
                        .filter(|f| f.level == super::linear_diagnose::Level::Error)
                        .count();
                    let warns = findings
                        .iter()
                        .filter(|f| f.level == super::linear_diagnose::Level::Warn)
                        .count();
                    let summary = match (errors, warns) {
                        (0, 0) => "the wiring joins up; nothing to fix".to_string(),
                        (0, w) => format!("{w} warning(s), no errors"),
                        (e, w) => format!("{e} error(s), {w} warning(s)"),
                    };
                    to_result(summary, &json!({ "findings": findings }))
                }
                Err(e) => tool_error(e),
            }
        }
        "run_list" => {
            let store = match state.store().await {
                Ok(s) => s,
                Err(e) => return tool_error(e),
            };
            let limit = args.get("limit").and_then(Value::as_i64).unwrap_or(50);
            match store.list_runs(limit).await {
                // `structuredContent` must be a JSON object, never a bare array.
                Ok(runs) => to_result(format!("{} run(s)", runs.len()), &json!({ "runs": runs })),
                Err(e) => tool_error(e.to_string()),
            }
        }
        "run_status" => {
            let id = s("run_id");
            if id.is_empty() {
                return tool_error("`run_id` is required");
            }
            let store = match state.store().await {
                Ok(s) => s,
                Err(e) => return tool_error(e),
            };
            match store.get_run(&id).await {
                Ok(Some(detail)) => to_result(format!("run {id}"), &detail),
                Ok(None) => tool_error(format!("run `{id}` not found")),
                Err(e) => tool_error(e.to_string()),
            }
        }
        "run_node_output" => {
            let id = s("run_id");
            let node = s("node");
            if id.is_empty() || node.is_empty() {
                return tool_error("`run_id` and `node` are required");
            }
            let store = match state.store().await {
                Ok(s) => s,
                Err(e) => return tool_error(e),
            };
            let tail = args
                .get("tail_lines")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(DEFAULT_TAIL_LINES);
            let artifact = args
                .get("include_artifact")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            match store.get_run(&id).await {
                Ok(Some(detail)) => match node_output(&detail, &node, tail, artifact) {
                    Ok(body) => to_result(format!("run {id} / {node}"), &body),
                    Err(e) => tool_error(e),
                },
                Ok(None) => tool_error(format!("run `{id}` not found")),
                Err(e) => tool_error(e.to_string()),
            }
        }
        "run_findings" => {
            let id = s("run_id");
            if id.is_empty() {
                return tool_error("`run_id` is required");
            }
            let store = match state.finding_store().await {
                Ok(s) => s,
                Err(e) => return tool_error(e),
            };
            match store.list_for_run(&id).await {
                Ok(rows) => to_result(
                    format!("{} finding state(s) for run {id}", rows.len()),
                    &json!({ "findings": rows }),
                ),
                Err(e) => tool_error(e.to_string()),
            }
        }
        "run_activity_errors" => {
            let store = match state.store().await {
                Ok(s) => s,
                Err(e) => return tool_error(e),
            };
            let project = s("project");
            let days = i("days", 14) as i32;
            // Bounds the raw scan, not the reply: the grouping collapses it.
            let scan = i("scan_limit", 5000);
            let limit = i("limit", 25).clamp(1, 200) as usize;
            let project = (!project.is_empty()).then_some(project);
            match store
                .activity_error_groups(project.as_deref(), days, scan)
                .await
            {
                Ok(mut groups) => {
                    let total: i64 = groups.iter().map(|g| g.count).sum();
                    groups.truncate(limit);
                    to_result(
                        format!(
                            "{} distinct failure(s), {total} occurrence(s), last {days}d",
                            groups.len()
                        ),
                        &json!({ "groups": groups }),
                    )
                }
                Err(e) => tool_error(e.to_string()),
            }
        }
        "run_linear_claim" => {
            let id = s("run_id");
            if id.is_empty() {
                return tool_error("`run_id` is required");
            }
            let store = match state.linear_claim_store().await {
                Ok(s) => s,
                Err(e) => return tool_error(e),
            };
            match store.claim_for_run(&id).await {
                Ok(Some(claim)) => to_result(
                    format!(
                        "run {id} — {} / phase {} / session {}",
                        claim.identifier,
                        claim.phase,
                        claim.agent_session_id.as_deref().unwrap_or("(none)")
                    ),
                    &claim,
                ),
                // Not an error: most runs are not Linear-triggered at all, and
                // "no row" is itself the answer when one was expected.
                Ok(None) => to_result(
                    format!("run {id} has no Linear claim"),
                    &json!({ "claim": null }),
                ),
                Err(e) => tool_error(e.to_string()),
            }
        }
        // ── Pull requests ───────────────────────────────────────────────────
        "issue_prs" => {
            let issue = s("issue").trim().to_string();
            if !is_issue_identifier(&issue) {
                return tool_error("`issue` must be a Linear identifier such as `ECOM-44`");
            }
            match issue_prs(state, &issue).await {
                Ok(body) => to_result(
                    format!(
                        "{issue}: {} run(s), {} PR(s)",
                        body["runs"].as_array().map_or(0, Vec::len),
                        body["prs"].as_array().map_or(0, Vec::len)
                    ),
                    &body,
                ),
                Err(e) => tool_error(e),
            }
        }
        "pr_status" => {
            let url = s("url");
            let Some(pr) = harness_sources::github::parse_pr_url(&url) else {
                return tool_error("`url` must be a GitHub pull request URL");
            };
            let project = s("project");
            let token = if project.is_empty() {
                state.github_token().await
            } else {
                state.github_token_for_project(&project).await
            };
            match harness_sources::github::GithubClient::new(token)
                .pr_snapshot(&pr)
                .await
            {
                Ok(snap) => to_result(format!("{url}: {}", snap.state), &snap),
                Err(e) => tool_error(e.0),
            }
        }
        "pr_diff" => {
            let url = s("url");
            let Some(pr) = harness_sources::github::parse_pr_url(&url) else {
                return tool_error("`url` must be a GitHub pull request URL");
            };
            let project = s("project");
            let token = if project.is_empty() {
                state.github_token().await
            } else {
                state.github_token_for_project(&project).await
            };
            match harness_sources::github::GithubClient::new(token)
                .pr_files(&pr)
                .await
            {
                Ok(files) => {
                    let path = s("path");
                    let view = harness_sources::github::diff_view(
                        &files,
                        (!path.is_empty()).then_some(path.as_str()),
                        PR_DIFF_BUDGET,
                    );
                    to_result(format!("{url}: {} file(s) changed", files.len()), &view)
                }
                Err(e) => tool_error(e.0),
            }
        }
        // ── Triggers: every kind, one interface ─────────────────────────────
        "facts_list" | "guard_report" => {
            match super::facts_routes::mcp_call(state, name, args).await {
                Ok((summary, body)) => to_result(summary, &body),
                Err(e) => tool_error(e),
            }
        }
        "improvements_list" | "improvements_act" => {
            match super::improvements_routes::mcp_call(state, actor, name, args).await {
                Ok((summary, body)) => to_result(summary, &body),
                Err(e) => tool_error(e),
            }
        }
        "trigger_list" | "trigger_save" | "trigger_delete" => {
            match super::trigger_tools::call(state, actor, name, args).await {
                Ok((summary, body)) => to_result(summary, &body),
                Err(e) => tool_error(e),
            }
        }
        // ── Schedules ───────────────────────────────────────────────────────
        "schedule_list" => match super::schedules_routes::list(state).await {
            Ok(rows) => to_result(
                format!("{} schedule(s)", rows.len()),
                &json!({ "schedules": rows }),
            ),
            Err((_, msg)) => tool_error(msg),
        },
        "schedule_preview" => match super::schedules_routes::preview(&s("cron"), &s("timezone")) {
            Ok(next) => to_result(
                format!(
                    "next: {}",
                    next.first().map(|t| t.to_rfc3339()).unwrap_or_default()
                ),
                &json!({ "next": next }),
            ),
            Err(e) => tool_error(e),
        },
        "schedule_create" | "schedule_update" | "schedule_delete" | "schedule_run_now" => {
            if let Err(e) = may_change_schedules(state, actor).await {
                return tool_error(e);
            }
            use super::schedules_routes as sched;
            let done = match name {
                "schedule_create" => {
                    let base = sched::ScheduleRequest {
                        name: String::new(),
                        project: String::new(),
                        workflow: String::new(),
                        cron: String::new(),
                        timezone: "UTC".into(),
                        task: String::new(),
                        enabled: true,
                        inputs: Default::default(),
                    };
                    sched::create(
                        state,
                        schedule_request(base, args),
                        actor.user_id.as_deref(),
                    )
                    .await
                    .map(|s| {
                        (
                            format!("created `{}`, next run {:?}", s.name, s.next_run_at),
                            json!(s),
                        )
                    })
                }
                "schedule_update" => match sched::get(state, &s("id")).await {
                    Ok(current) => {
                        let req =
                            schedule_request(sched::ScheduleRequest::from_schedule(&current), args);
                        sched::update(state, &s("id"), req, actor.user_id.as_deref())
                            .await
                            .map(|s| {
                                (
                                    format!("updated `{}`, next run {:?}", s.name, s.next_run_at),
                                    json!(s),
                                )
                            })
                    }
                    Err(e) => Err(e),
                },
                "schedule_delete" => sched::delete(state, &s("id"))
                    .await
                    .map(|()| ("deleted".to_string(), json!({ "deleted": s("id") }))),
                _ => sched::run_now(state, &s("id"))
                    .await
                    .map(|run_id| (format!("started run {run_id}"), json!({ "run_id": run_id }))),
            };
            match done {
                Ok((summary, body)) => to_result(summary, &body),
                Err((_, msg)) => tool_error(msg),
            }
        }
        "workflow_models" => {
            match resolve_workflow_models(state, &s("workflow"), Some(&s("project"))) {
                Ok(pairs) => to_result(
                    format!("{} model pair(s) in `{}`", pairs.len(), s("workflow")),
                    &json!({ "pairs": pairs }),
                ),
                Err((_status, msg)) => tool_error(msg),
            }
        }
        "run_trigger_pair" => {
            // swap_from / variant_a / variant_b are {provider, model} objects.
            let model_ref = |k: &str| -> Option<ModelRef> {
                args.get(k)
                    .and_then(|v| serde_json::from_value::<ModelRef>(v.clone()).ok())
            };
            let (Some(swap_from), Some(variant_a), Some(variant_b)) = (
                model_ref("swap_from"),
                model_ref("variant_a"),
                model_ref("variant_b"),
            ) else {
                return tool_error(
                    "`swap_from`, `variant_a`, and `variant_b` are required {provider, model} objects",
                );
            };
            let req = CreateRunPairRequest {
                triggered_by: actor.user_id.clone(),
                trigger_source: actor.source.clone(),
                trigger_actor: actor.actor.clone(),
                workflow: s("workflow"),
                title: args
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                description: s("description"),
                args: String::new(),
                real: args.get("real").and_then(Value::as_bool).unwrap_or(true),
                base_branch: args
                    .get("base_branch")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                project: Some(s("project")),
                swap_from,
                variant_a,
                variant_b,
            };
            match start_run_pair(state, req).await {
                Ok(resp) => to_result(
                    format!(
                        "A/B pair started: {} (a={}, b={})",
                        resp.pair_id, resp.run_id_a, resp.run_id_b
                    ),
                    &resp,
                ),
                Err((_status, msg)) => tool_error(msg),
            }
        }

        // ── Authoring ───────────────────────────────────────────────────────
        // Custom workflows are GLOBAL (like bundled): they live in the server's
        // `project_root` and apply to every project, so these ignore `project`
        // and resolve against the global root the editor authors into.
        "workflow_catalog" => {
            let creds = crate::http::credentials_routes::connected_clis().await;
            let installed = crate::http::system_routes::installed_cli_versions().await;
            let mut catalog = match serde_json::to_value(authoring::catalog_with(
                &state.project_root,
                creds,
                &installed,
            )) {
                Ok(v) => v,
                Err(e) => return tool_error(e.to_string()),
            };
            // Steps people saved in the builder: insert one with
            // `workflow_set_node`, giving it an id and its `depends_on`.
            let saved = match state.saved_step_store().await {
                Ok(store) => store.list().await.unwrap_or_default(),
                Err(_) => Vec::new(),
            };
            catalog["saved_steps"] = saved
                .into_iter()
                .map(|s| {
                    json!({
                        "label": s.label,
                        "description": s.description,
                        "node": serde_json::from_str::<Value>(&s.node).unwrap_or(Value::Null),
                    })
                })
                .collect();
            catalog["mcp_servers"] = super::mcp_registry::catalog_entries(state).await;
            to_result("catalog".to_string(), &catalog)
        }
        "workflow_list" => {
            let list = authoring::list_workflows(&state.project_root);
            to_result(
                format!("{} workflow(s)", list.len()),
                &json!({ "workflows": list }),
            )
        }
        "workflow_get" => match authoring::get_workflow(&state.project_root, &s("name")) {
            Ok(src) => to_result(src.yaml.clone(), &src),
            Err(e) => tool_error(e),
        },
        "workflow_validate" => {
            let v = authoring::validate_workflow(&s("yaml"));
            let text = if v.valid {
                format!("valid: {} step(s)", v.nodes.len())
            } else {
                format!("invalid: {}", v.error.clone().unwrap_or_default())
            };
            to_result(text, &v)
        }
        "workflow_save" => {
            match authoring::save_workflow(&state.project_root, &s("name"), &s("yaml")) {
                Ok(()) => {
                    super::workflows_routes::record_edit_as(
                        state,
                        &s("name"),
                        actor.user_id.as_deref(),
                        actor.actor.as_deref(),
                        super::workflows_routes::EDIT_SOURCE_MCP,
                    )
                    .await;
                    to_result(
                        format!("saved `{}`", s("name")),
                        &json!({ "saved": true, "name": s("name") }),
                    )
                }
                Err(e) => tool_error(e),
            }
        }
        // Delete a CUSTOM workflow (bundled defaults have no file → can't be
        // deleted; the call reports that rather than silently no-op'ing).
        // ── The workflow library ────────────────────────────────────────────
        "library_list" => match super::library_routes::browse(state).await {
            Ok(entries) => to_result(
                format!("{} workflow(s) in the library", entries.len()),
                &entries,
            ),
            Err(e) => tool_error(e.message()),
        },
        "library_install" => {
            let name = args.get("name").and_then(Value::as_str);
            match super::library_routes::install_workflow(state, &s("slug"), name, actor).await {
                Ok(done) => to_result(
                    format!(
                        "installed `{}` as `{}` at version {}",
                        s("slug"),
                        done.installed_as,
                        done.version
                    ),
                    &done,
                ),
                // A name conflict is a question, not a failure: the caller
                // retries with `name`. It reads as an error here because MCP
                // has no other channel, so the message has to carry the answer.
                Err(e) => tool_error(e.message()),
            }
        }
        "library_uninstall" => {
            match super::library_routes::uninstall_workflow(state, &s("slug")).await {
                Ok(name) => to_result(
                    format!("uninstalled `{}` (was `{name}`)", s("slug")),
                    &json!({ "uninstalled": name, "slug": s("slug") }),
                ),
                Err(e) => tool_error(e.message()),
            }
        }
        "workflow_delete" => {
            match authoring::delete_project_workflow(&state.project_root, &s("name")) {
                Ok(true) => {
                    // The workflow is gone, so its provenance should be too —
                    // otherwise a new workflow reusing the name inherits an
                    // author who never saw it.
                    if let Ok(store) = state.workflow_author_store().await {
                        if let Err(e) = store.forget(&s("name")).await {
                            tracing::warn!("mcp: could not forget who wrote {}: {e}", s("name"));
                        }
                    }
                    // Same for its library record, if it came from there: the
                    // file is gone, so the Library must stop calling it
                    // installed and the registry must stop counting it.
                    super::library_routes::forget_installed(state, &s("name")).await;
                    to_result(
                        format!(
                            "deleted custom workflow `{}` — it is in the bin for {} days (workflow_trash / workflow_restore)",
                            s("name"),
                            authoring::TRASH_RETENTION_DAYS
                        ),
                        &json!({ "deleted": true, "name": s("name") }),
                    )
                }
                Ok(false) => tool_error(format!(
                    "`{}` is not a custom workflow — bundled defaults can't be deleted",
                    s("name")
                )),
                Err(e) => tool_error(e),
            }
        }
        "workflow_trash" => {
            let bin = authoring::list_trash(&state.project_root);
            to_result(
                format!("{} deleted workflow(s) in the bin", bin.len()),
                &json!({ "trash": bin }),
            )
        }
        "workflow_versions" => match authoring::list_versions(&state.project_root, &s("name")) {
            Ok(versions) => to_result(
                format!("{} earlier version(s) of `{}`", versions.len(), s("name")),
                &json!({ "versions": versions }),
            ),
            Err(e) => tool_error(e),
        },
        "workflow_restore_version" => {
            match authoring::restore_version(&state.project_root, &s("name"), &s("id")) {
                Ok(()) => {
                    state_after(
                        state,
                        actor,
                        &s("name"),
                        format!("restored version `{}` of `{}`", s("id"), s("name")),
                    )
                    .await
                }
                Err(e) => tool_error(e),
            }
        }
        "workflow_restore" => match authoring::restore_workflow(&state.project_root, &s("id")) {
            Ok(name) => {
                super::workflows_routes::record_edit_as(
                    state,
                    &name,
                    actor.user_id.as_deref(),
                    actor.actor.as_deref(),
                    super::workflows_routes::EDIT_SOURCE_MCP,
                )
                .await;
                to_result(
                    format!("restored `{name}`"),
                    &json!({ "restored": true, "name": name }),
                )
            }
            Err(e) => tool_error(e.to_string()),
        },
        "workflow_create" => {
            let r = authoring::create_workflow(
                &state.project_root,
                &s("name"),
                args.get("description").and_then(Value::as_str),
                args.get("provider").and_then(Value::as_str),
                args.get("model").and_then(Value::as_str),
            );
            match r {
                Ok(()) => {
                    state_after(state, actor, &s("name"), format!("created `{}`", s("name"))).await
                }
                Err(e) => tool_error(e),
            }
        }
        "workflow_set_node" => {
            let node = args.get("node").cloned().unwrap_or(Value::Null);
            match authoring::set_node(&state.project_root, &s("name"), node) {
                Ok(()) => {
                    state_after(
                        state,
                        actor,
                        &s("name"),
                        format!("set node in `{}`", s("name")),
                    )
                    .await
                }
                Err(e) => tool_error(e),
            }
        }
        "workflow_set_ui" => {
            let ui = args.get("ui").cloned().unwrap_or(Value::Null);
            match authoring::set_ui(&state.project_root, &s("name"), ui) {
                Ok(()) => {
                    state_after(
                        state,
                        actor,
                        &s("name"),
                        format!("set ui on `{}`", s("name")),
                    )
                    .await
                }
                Err(e) => tool_error(e),
            }
        }
        "workflow_remove_node" => {
            match authoring::remove_node(&state.project_root, &s("name"), &s("id")) {
                Ok(()) => {
                    state_after(
                        state,
                        actor,
                        &s("name"),
                        format!("removed `{}` from `{}`", s("id"), s("name")),
                    )
                    .await
                }
                Err(e) => tool_error(e),
            }
        }
        "workflow_connect" => {
            match authoring::connect_nodes(&state.project_root, &s("name"), &s("from"), &s("to")) {
                Ok(()) => {
                    state_after(
                        state,
                        actor,
                        &s("name"),
                        format!("connected `{}` -> `{}`", s("from"), s("to")),
                    )
                    .await
                }
                Err(e) => tool_error(e),
            }
        }
        other => tool_error(format!("unknown tool `{other}`")),
    }
}

/// The tool catalog. Every tool is project-scoped (`project` argument), since
/// one hosted endpoint serves all registered cluster projects.
fn mcp_tools() -> Vec<Value> {
    let project = json!({ "type": "string", "description": "Registered cluster project." });
    vec![
        json!({
            "name": "run_trigger",
            "description": "Start a workflow run in a project (e.g. task). Executes for real and returns the run_id; track it with run_status.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "project": project,
                    "workflow": { "type": "string", "description": "Workflow name; empty = the project's default workflow." },
                    "description": { "type": "string", "description": "The task spec / what to build (fed to nodes as $ARGUMENTS)." },
                    "title": { "type": "string", "description": "Human title for the run." },
                    "base_branch": { "type": "string", "description": "Git base branch; empty = project default." },
                    "real": { "type": "boolean", "description": "Actually execute (default true). false = echo/dry-run." },
                    "inputs": { "type": "object", "description": "Values for the workflow's declared inputs, by name (see workflow_get's `inputs:`). Unset ones take their default; a wrong one is refused before the run starts.", "additionalProperties": { "type": ["string", "number", "boolean"] } }
                },
                "required": ["project", "description"],
            }
        }),
        json!({
            "name": "linear_states",
            "description": "A project's Linear teams and their workflow statuses — id, name and category (backlog/unstarted/started/completed/canceled). Read-only. Use before configuring or explaining a binding: every other tool here names a status by id, and this is what turns an id into the column a person sees on their board, or tells you a column they expect does not exist.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": { "project": { "type": "string", "description": "Registered project whose Linear connection to read." } },
                "required": ["project"],
            }
        }),
        json!({
            "name": "linear_bindings",
            "description": "A project's Linear trigger bindings, with every status resolved to its column name rather than its id. Read-only. Shows which column each workflow claims from, where a completed run leaves the issue (`ready`, and `piece_ready` for a piece of an epic), and whether the binding is enabled and live. Use to answer 'what is wired up' before changing anything.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": { "project": { "type": "string" } },
                "required": ["project"],
            }
        }),
        json!({
            "name": "linear_request_changes",
            "description": "Hand agreed changes to a Linear issue's EXISTING pull request over to the team's revise path, instead of starting a run. Posts `changes` on the issue as a comment credited to the person you are talking to, makes sure the issue is delegated to the harness, and moves it to `state`: a column an enabled trigger in this project watches for that team (find it with trigger_list, e.g. the one that runs revise-task). That trigger then revises the PR with its normal Linear updates. Refused when no trigger watches that column. Needs the person's confirmation. Write `changes` as the full instruction a developer could act on alone: what to change, where, and why, including what you agreed in the conversation.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "project": { "type": "string" },
                    "issue": { "type": "string", "description": "The issue identifier, e.g. ECOM-854" },
                    "state": { "type": "string", "description": "The status to move it to, by name, e.g. Changes requested" },
                    "changes": { "type": "string", "description": "Markdown: the agreed changes, complete" }
                },
                "required": ["project", "issue", "state", "changes"],
            }
        }),
        json!({
            "name": "linear_check",
            "description": "Diagnose a project's Linear wiring: does the relay of columns actually join up? Read-only. A binding moves an issue to a column expecting a *different* binding to claim it from there — and nothing enforces that. A ready status no binding polls means the run succeeds, the move succeeds, and the work is parked forever with no error anywhere; for an epic, the feature stops advancing overnight and the only symptom is absence. Returns findings at `error` (work will be dropped or never start), `warn` (works, but probably not as intended) and `ok` (the chain, stated so the report reads whole). Run this when an issue or an epic stopped for no visible reason, and after changing any binding.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": { "project": { "type": "string" } },
                "required": ["project"],
            }
        }),
        json!({
            "name": "run_list",
            "description": "List recent runs (most recent first) with status and per-node rows. Each run carries `trigger_source` (ui / mcp / linear-webhook / linear-poller, or the coarse `linear` on rows predating the split), `trigger_actor` (the person, for a reader), and `triggered_by` (their harness account id, absent when they have none here).",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "limit": { "type": "integer", "description": "Max runs to return (default 50)." }
                }
            }
        }),
        json!({
            "name": "run_status",
            "description": "Get one run's status and per-node detail by run_id. Each node also carries `error_count`: failing tool calls recorded inside it. That is independent of the node's `status` — a node can finish `success` having fought a broken command a dozen times — so a non-zero count is not a failure, it means the node worked around something and the run is worth reading the activity feed for.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": { "run_id": { "type": "string" } },
                "required": ["run_id"],
            }
        }),
        json!({
            "name": "run_node_output",
            "description": "One step's output from a run, instead of every step's at once (run_status returns them all, which is a lot to read for one question). Returns the node's status, provider/model, note, and the last `tail_lines` lines of its output (default 200; 0 for all), with `total_lines` so you can tell when there is more. `include_artifact` adds the artifact the step wrote (e.g. the plan). Read-only. Use it for 'what went wrong in step X' after run_status has told you which step failed.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "run_id": { "type": "string" },
                    "node": { "type": "string", "description": "The step's node id, as run_status lists it." },
                    "tail_lines": { "type": "integer", "description": "How many lines from the end (default 200; 0 for all)." },
                    "include_artifact": { "type": "boolean", "description": "Also return the artifact the step wrote." }
                },
                "required": ["run_id", "node"],
            }
        }),
        json!({
            "name": "run_findings",
            "description": "Read the per-finding state a human set in a run's report: each finding's `finding_key` (category::title) + `action` — built | issued | ignored | checked | passed | failed | approved | rejected | applied — plus any `ref_run_id` / Linear `issue_identifier`+`issue_url`. Use to see which report items a person marked, e.g. which manual test scenarios passed vs failed. Findings with no recorded state are absent from the list.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": { "run_id": { "type": "string" } },
                "required": ["run_id"],
            }
        }),
        json!({
            "name": "run_activity_errors",
            "description": "Recurring agent-side failures across runs — what the agents keep tripping over, rather than one run's feed. Each group is identical failures collapsed together: `count` occurrences over `runs` distinct runs, the most recent of those in `run_ids` (capped, newest first — use them to tell whether a run you are looking at is one of them), the `workflow`, the `nodes` they happened in, a verbatim `sample`, and first/last seen. Most-repeated first. Use it to decide what belongs in a project's CLAUDE.md: a failure with a high `runs` count is a property of the project (a missing generated file, an absent credential, a command that isn't where the agent looked), not one agent's bad luck. Optional `project` narrows to one project, `days` sets the window (default 14), `limit` caps the groups returned (default 25). Note that a search matching nothing is not counted as a failure.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "project": { "type": "string" },
                    "days": { "type": "integer" },
                    "limit": { "type": "integer" },
                    "scan_limit": { "type": "integer" }
                },
            }
        }),
        json!({
            "name": "run_linear_claim",
            "description": "Read how a run is tied back to Linear — the claim row the poller sweeps every 30s to report progress and move the issue. Returns `identifier`, `issue_id`, `phase` (claimed | in_review | done), `agent_session_id` (the delegated agent session progress is posted into; null for a column-polled run), `reported_nodes` (which steps have already been announced) and `last_activity_at` (when the session last heard anything). Use when a Linear issue or agent session is not receiving updates for a running run: no row means the run was never linked, a null `agent_session_id` means there is no session to post into, and a `last_activity_at` far behind the run's progress means the posts are being rejected or the poller is not sweeping.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": { "run_id": { "type": "string" } },
                "required": ["run_id"],
            }
        }),
        json!({
            "name": "issue_prs",
            "description": "Every run fired for a Linear issue (by identifier, e.g. ECOM-44), newest first, and the pull request each one opened, with each PR's live state from GitHub: `state` (open / closed / merged), `draft`, head commit, CI `checks` (passed / failed / pending counts, plus the names of failing checks) and `preview_url` (the preview deployment of the head commit, e.g. from Vercel). Each run carries its `status` and, when it failed, the `failed_node`. Read-only. Use it to answer 'this issue has two PRs, which one do I test?' — typically a run that failed after opening its PR and a rerun that opened another. Recommend the newest open PR whose run completed and whose checks are green, say why the other is worse in plain terms, and give its preview link. Reruns are found because they keep the issue identifier in the run title.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": { "issue": { "type": "string", "description": "Linear issue identifier, e.g. ECOM-44." } },
                "required": ["issue"],
            }
        }),
        json!({
            "name": "pr_status",
            "description": "One GitHub pull request's live state: open / closed / merged, draft, head commit, CI checks (with failing check names) and the preview deployment URL. Read-only. Pass `project` to read it with that project's GitHub credential (needed for a private repo when the global one has no access).",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "url": { "type": "string", "description": "https://github.com/<owner>/<repo>/pull/<n>" },
                    "project": { "type": "string", "description": "Project whose GitHub credential to use; empty = the global one." }
                },
                "required": ["url"],
            }
        }),
        json!({
            "name": "pr_diff",
            "description": "What a GitHub pull request changes: every changed file with its additions and deletions, and the diffs. Read-only. Diffs come whole per file up to a size budget; a file past it is listed with `patch_omitted`, so ask again with `path` (a file, or a folder prefix) to read it. Pass `project` as for pr_status.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "url": { "type": "string", "description": "https://github.com/<owner>/<repo>/pull/<n>" },
                    "path": { "type": "string", "description": "Only this file, or files under this folder; their diffs are returned whole." },
                    "project": { "type": "string", "description": "Project whose GitHub credential to use; empty = the global one." }
                },
                "required": ["url"],
            }
        }),
        json!({
            "name": "schedule_list",
            "description": "Every scheduled workflow: name, project, workflow, cron and timezone, task text, enabled, next run (UTC) and the last run it started. Read-only.",
            "inputSchema": { "type": "object", "additionalProperties": false, "properties": {} }
        }),
        json!({
            "name": "schedule_preview",
            "description": "The next five times a five-field cron expression fires in a timezone, or why it is invalid. Read-only; use it before creating a schedule.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "cron": { "type": "string", "description": "minute hour day-of-month month day-of-week, e.g. `0 8 * * 1` for Mondays at 08:00" },
                    "timezone": { "type": "string", "description": "IANA timezone, e.g. Europe/Copenhagen" }
                },
                "required": ["cron", "timezone"],
            }
        }),
        json!({
            "name": "schedule_create",
            "description": "Schedule a workflow to run against a project at set times, with no Linear issue behind it (e.g. a weekly report). The task text becomes the run's $ARGUMENTS. Administrators only.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "name": { "type": "string", "description": "Also titles each run, with the date." },
                    "project": { "type": "string" },
                    "workflow": { "type": "string" },
                    "cron": { "type": "string", "description": "Five fields, read in `timezone`." },
                    "timezone": { "type": "string", "description": "IANA timezone; default UTC." },
                    "task": { "type": "string", "description": "What each run is asked to do." },
                    "enabled": { "type": "boolean", "description": "Default true; false creates it paused." }
                },
                "required": ["name", "project", "workflow", "cron"],
            }
        }),
        json!({
            "name": "schedule_update",
            "description": "Change a schedule; only the fields given change. The next run is recomputed from now. `enabled: false` pauses it. Administrators only.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "id": { "type": "string", "description": "From schedule_list." },
                    "name": { "type": "string" },
                    "project": { "type": "string" },
                    "workflow": { "type": "string" },
                    "cron": { "type": "string" },
                    "timezone": { "type": "string" },
                    "task": { "type": "string" },
                    "enabled": { "type": "boolean" }
                },
                "required": ["id"],
            }
        }),
        json!({
            "name": "schedule_delete",
            "description": "Delete a schedule. Runs it already started are kept. Administrators only.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": { "id": { "type": "string" } },
                "required": ["id"],
            }
        }),
        json!({
            "name": "schedule_run_now",
            "description": "Start one run of a schedule now, e.g. to try it out. Its next scheduled time is unchanged. Administrators only.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": { "id": { "type": "string" } },
                "required": ["id"],
            }
        }),
        json!({
            "name": "workflow_models",
            "description": "List the distinct provider+model pairs a workflow uses (default, nodes, loop bodies) — the candidate swap targets for an A/B test.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "project": project,
                    "workflow": { "type": "string", "description": "Workflow name." }
                },
                "required": ["project", "workflow"],
            }
        }),
        json!({
            "name": "run_trigger_pair",
            "description": "Start an A/B pair: two runs of the same task that differ only by which model the swap_from steps use. Arm A swaps swap_from→variant_a, arm B swaps swap_from→variant_b; pick variant_a == swap_from to make A the baseline. Returns pair_id + both run_ids.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "project": project,
                    "workflow": { "type": "string", "description": "Workflow name; empty = the project's default." },
                    "description": { "type": "string", "description": "The task spec (fed to nodes as $ARGUMENTS)." },
                    "title": { "type": "string", "description": "Human title for the pair." },
                    "base_branch": { "type": "string", "description": "Git base branch; empty = project default." },
                    "swap_from": { "type": "object", "description": "The steps under test, by current provider+model.", "properties": { "provider": { "type": "string" }, "model": { "type": "string" } }, "required": ["provider", "model"] },
                    "variant_a": { "type": "object", "description": "Arm A model (often == swap_from).", "properties": { "provider": { "type": "string" }, "model": { "type": "string" } }, "required": ["provider", "model"] },
                    "variant_b": { "type": "object", "description": "Arm B model (the challenger).", "properties": { "provider": { "type": "string" }, "model": { "type": "string" } }, "required": ["provider", "model"] }
                },
                "required": ["project", "description", "swap_from", "variant_a", "variant_b"],
            }
        }),
        json!({
            "name": "workflow_catalog",
            "description": "List the building blocks for authoring a workflow: node kinds, provider/model hints, commands, trigger rules. Workflows are global.",
            "inputSchema": { "type": "object", "additionalProperties": false, "properties": {} }
        }),
        json!({
            "name": "workflow_list",
            "description": "List the workflows available here. Each row carries `source` (bundled = ships with the harness, project = written or installed here) and `overrides_bundled` — true when a project workflow is standing in front of a built-in of the same name, which is invisible otherwise because the built-in is then not listed at all. `installed` is present when it came from the library (with its slug and version), and `authorship` when somebody's edit was recorded.",
            "inputSchema": { "type": "object", "additionalProperties": false, "properties": {} }
        }),
        json!({
            "name": "library_list",
            "description": "Browse the public workflow library, annotated with what is installed on this harness. Each entry has `slug` (the library's id), `title`, `description`, `tags`, `official` (published by the project rather than by a person), `publisher`, `latest_version` and `installs`, plus `installed_as` / `installed_version` / `update_available` for this harness. Prefer installing an existing workflow over authoring a near-duplicate. Errors when the library is switched off or unreachable — which is not the same as it being empty.",
            "inputSchema": { "type": "object", "additionalProperties": false, "properties": {} }
        }),
        json!({
            "name": "library_install",
            "description": "Install a library workflow, or update an already-installed one to the latest version — the same call for both. Makes a copy on this harness; nothing changes under it afterwards until asked. Answers with a conflict rather than overwriting when the name is already in use here: retry with `name` set to install it under a different one. A workflow that has no published version cannot be installed.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "slug": { "type": "string", "description": "The library's identifier for the workflow." },
                    "name": { "type": "string", "description": "Install under this local name instead of the slug. How to answer a name conflict." }
                },
                "required": ["slug"],
            }
        }),
        json!({
            "name": "library_uninstall",
            "description": "Remove a workflow installed from the library and stop this harness being counted as an install of it. Deletes the workflow file; a workflow that was written here rather than installed is not affected.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": { "slug": { "type": "string" } },
                "required": ["slug"],
            }
        }),
        json!({
            "name": "workflow_get",
            "description": "Get a workflow's editable YAML by name.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": { "name": { "type": "string" } },
                "required": ["name"],
            }
        }),
        json!({
            "name": "workflow_validate",
            "description": "Validate candidate workflow YAML (parse + cycle/dependency/body checks). Returns the first error or the node summaries.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": { "yaml": { "type": "string" } },
                "required": ["yaml"],
            }
        }),
        json!({
            "name": "workflow_save",
            "description": "Validate then save a global workflow to .harness/workflows/<name>.yaml (runnable by every project). The YAML may include a top-level `ui:` block ({ nav: { label, icon }, report: { label, verdict_node?, scored?, actions?, status?, layout? } }) to give the workflow a left-nav entry + a findings/report tab; or set it incrementally with workflow_set_ui. A top-level `improvements: { every: N }` (3-100) switches on improvement suggestions: after every N finished runs per project the harness reviews them and suggests changes, read with improvements_list.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": { "name": { "type": "string" }, "yaml": { "type": "string" } },
                "required": ["name", "yaml"],
            }
        }),
        json!({
            "name": "workflow_delete",
            "description": "Delete a CUSTOM workflow by name. Bundled defaults have no file and can't be deleted. It goes to the bin for 14 days, where workflow_trash lists it and workflow_restore puts it back.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": { "name": { "type": "string" } },
                "required": ["name"],
            }
        }),
        json!({
            "name": "workflow_trash",
            "description": "List deleted workflows that can still be restored, newest first: each has `id` (what workflow_restore takes), `name`, `deleted_at` and `expires_at` (unix seconds). Entries are cleared out 14 days after deletion.",
            "inputSchema": { "type": "object", "additionalProperties": false, "properties": {} }
        }),
        json!({
            "name": "workflow_versions",
            "description": "List a workflow's earlier versions, newest first: each has `id` and `saved_at` (unix seconds). A save keeps what it replaces; edits less than 5 minutes apart count as one version, and the newest 20 are kept.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": { "name": { "type": "string" } },
                "required": ["name"],
            }
        }),
        json!({
            "name": "workflow_restore_version",
            "description": "Make an earlier version of a workflow current, by `name` and the version `id` from workflow_versions. The version it replaces is kept, so a restore can be undone the same way.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": { "name": { "type": "string" }, "id": { "type": "string" } },
                "required": ["name", "id"],
            }
        }),
        json!({
            "name": "workflow_restore",
            "description": "Restore a deleted workflow from the bin by its `id` from workflow_trash, under its original name. Refuses when a workflow of that name exists again rather than overwriting it.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": { "id": { "type": "string" } },
                "required": ["id"],
            }
        }),
        json!({
            "name": "workflow_create",
            "description": "Create a new, empty workflow (build it up with workflow_set_node / workflow_connect, and optionally workflow_set_ui for a nav entry + report tab). Errors if one already exists.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "name": { "type": "string" },
                    "description": { "type": "string" },
                    "provider": { "type": "string", "description": "Default provider (claude/pi/cursor)." },
                    "model": { "type": "string" }
                },
                "required": ["name"],
            }
        }),
        json!({
            "name": "workflow_set_node",
            "description": "Add or replace (by id) one node — no YAML. `node` has `id` and exactly one body field (prompt | bash | command | script | loop | approval | cancel | linear | route) plus optional depends_on, when, category, group, provider, model, context, trigger_rule, timeout, output_format, mcp, browser (`false` takes the headless browser away from a step that must not start the app). `group` is a label: steps that share one are drawn in a box that folds into a single step, in the editor and on a run; nothing outside a group may sit between two of its steps. `mcp` lists MCP servers from workflow_catalog `mcp_servers`: a name for all its enabled tools, or {\"server\",\"tools\":[...]} for fewer. Validates the whole DAG. A `route` node ({\"routes\":[{\"name\",\"description\",\"when\"}],\"prompt\",\"default\"}) picks one route: rules first, then the prompt asks a model, then the default; a downstream step runs on route X with when: \"$<id>.output.route == 'X'\".",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "name": { "type": "string" },
                    "node": {
                        "type": "object",
                        "properties": { "id": { "type": "string" } },
                        "required": ["id"]
                    }
                },
                "required": ["name", "node"],
            }
        }),
        json!({
            "name": "workflow_set_ui",
            "description": "Set (or clear) the workflow's `ui:` block — a left-nav entry and/or a findings/report tab on its runs. Pass `ui` as { nav?: { label, icon? }, report?: { label, verdict_node?, scored?, actions?, status? } }, or null to clear. `icon` is a key from: shield, world-search, zoom-code, search, report, checklist. `report.verdict_node` names the node whose JSON output ({ summary?, score?, findings: [{ title, severity?, category?, detail?, fix?, location? }] }) is the verdict; `scored:true` shows a score + dimension bars + history. `actions` opts into per-finding buttons (default none = a clean read-only list): any of build (the default workflow, task), issue (Linear), ignore, approve (Approve / Reject what the finding proposes). `apply: { workflow, label?, categories? }` (needs approve) adds a button that starts that workflow in the same project with the approved findings as its input, and marks them applied. `categories` limits Approve, and what is sent, to the finding categories the workflow acts on. `status` adds a per-item control: none (default), check (a tested checkbox), or pass_fail (Passed/Failed) — the marks are readable back via run_findings. `layout: table` shows totals, filters and one sortable row per finding instead of cards; use it for many findings, and give each finding `id` (unique), `score` (0-1) and `duration_ms` where they apply.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "name": { "type": "string" },
                    "ui": {
                        "type": ["object", "null"],
                        "properties": {
                            "nav": {
                                "type": "object",
                                "properties": {
                                    "label": { "type": "string" },
                                    "icon": { "type": "string" }
                                },
                                "required": ["label"]
                            },
                            "report": {
                                "type": "object",
                                "properties": {
                                    "label": { "type": "string" },
                                    "verdict_node": { "type": "string" },
                                    "scored": { "type": "boolean" },
                                    "actions": {
                                        "type": "array",
                                        "items": { "enum": ["build", "issue", "ignore", "approve"] }
                                    },
                                    "status": { "enum": ["none", "check", "pass_fail"] },
                                    "layout": { "enum": ["list", "table"] },
                                    "apply": {
                                        "type": "object",
                                        "properties": {
                                            "workflow": { "type": "string" },
                                            "label": { "type": "string" },
                                            "categories": { "type": "array", "items": { "type": "string" } }
                                        },
                                        "required": ["workflow"]
                                    }
                                },
                                "required": ["label"]
                            }
                        }
                    }
                },
                "required": ["name", "ui"],
            }
        }),
        json!({
            "name": "workflow_remove_node",
            "description": "Remove a node by id and strip it from every dependent's depends_on.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": { "name": { "type": "string" }, "id": { "type": "string" } },
                "required": ["name", "id"],
            }
        }),
        json!({
            "name": "workflow_connect",
            "description": "Add a dependency edge: `to` now depends on `from`. Catches unknown ids and cycles.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "name": { "type": "string" },
                    "from": { "type": "string", "description": "Upstream node id (runs first)." },
                    "to": { "type": "string", "description": "Downstream node id (gains the dependency)." }
                },
                "required": ["name", "from", "to"],
            }
        }),
    ]
    .into_iter()
    .chain(super::trigger_tools::tool_defs())
    .chain(super::improvements_routes::mcp_tool_defs())
    .chain(super::facts_routes::mcp_tool_defs())
    .collect()
}

// ── JSON-RPC / MCP result helpers ────────────────────────────────────────────

fn success(id: Option<Value>, result: Value) -> Option<Value> {
    let id = id?;
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn error(id: Option<Value>, code: i32, message: impl Into<String>) -> Option<Value> {
    error_with_data(id, code, message, None)
}

fn error_with_data(
    id: Option<Value>,
    code: i32,
    message: impl Into<String>,
    data: Option<Value>,
) -> Option<Value> {
    let id = id.unwrap_or(Value::Null);
    let mut body = json!({ "code": code, "message": message.into() });
    if let Some(data) = data {
        body["data"] = data;
    }
    Some(json!({ "jsonrpc": "2.0", "id": id, "error": body }))
}

/// A successful tool result: human text + structured content.
pub(crate) fn to_result(text: impl Into<String>, structured: &impl serde::Serialize) -> Value {
    let structured = serde_json::to_value(structured).unwrap_or(Value::Null);
    json!({
        "content": [ { "type": "text", "text": text.into() } ],
        "structuredContent": structured,
        "isError": false,
    })
}

pub(crate) fn tool_error(message: impl Into<String>) -> Value {
    json!({
        "content": [ { "type": "text", "text": message.into() } ],
        "isError": true,
    })
}

/// Lines of a node's output `run_node_output` returns unless asked for more.
const DEFAULT_TAIL_LINES: usize = 200;

/// The last `tail` lines of `text` (all of it when `tail` is 0), and how many
/// lines it has in total.
fn tail_lines(text: &str, tail: usize) -> (String, usize) {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    if tail == 0 || tail >= total {
        return (text.to_string(), total);
    }
    (lines[total - tail..].join("\n"), total)
}

/// One node of a run, for `run_node_output`. An unknown node names the ones
/// there are, so a wrong guess costs one call rather than a run_status.
fn node_output(
    detail: &harness_persist::RunDetail,
    node: &str,
    tail: usize,
    include_artifact: bool,
) -> Result<Value, String> {
    let Some(n) = detail.nodes.iter().find(|n| n.node_id == node) else {
        let ids: Vec<&str> = detail.nodes.iter().map(|n| n.node_id.as_str()).collect();
        return Err(format!(
            "no step `{node}` in this run (steps: {})",
            ids.join(", ")
        ));
    };
    let (output, total) = tail_lines(&n.output, tail);
    let mut out = json!({
        "node": n.node_id,
        "status": n.status,
        "provider": n.provider,
        "model": n.model,
        "note": n.note,
        "error_count": n.error_count,
        "output": output,
        "total_lines": total,
        "truncated": tail != 0 && total > tail,
    });
    if include_artifact {
        out["artifact"] = json!(n.artifact_content);
    }
    Ok(out)
}

/// Tools a chat agent may ask for but not run: each starts work or removes
/// something, so the person confirms it in the chat panel first. Everything
/// else is a read, or an authoring edit that keeps the version it replaced.
pub(crate) const NEEDS_CONFIRMATION: &[&str] = &[
    "run_trigger",
    "run_trigger_pair",
    // Comments on an issue and moves it, which starts a run through its trigger.
    "linear_request_changes",
    "workflow_delete",
    "library_uninstall",
    // A schedule starts runs by itself from then on, so setting one up or
    // changing it is as weighty as starting a run.
    "schedule_create",
    "schedule_update",
    "schedule_delete",
    "schedule_run_now",
    // A trigger starts runs by itself from then on, the same as a schedule.
    "trigger_save",
    "trigger_delete",
    // Starts a review, or a run applying a suggestion.
    "improvements_act",
];

/// Changing schedules is for administrators, as on the Schedules page.
///
/// Without accounts there are no roles. With them, a personal token or a chat
/// turn must belong to an administrator. The shared MCP key belongs to nobody
/// in particular; an administrator issued it, and it already starts runs and
/// deletes workflows, so it may change schedules too.
pub(crate) async fn may_change_schedules(
    state: &Arc<RunsState>,
    actor: &super::runs_routes::TriggerInfo,
) -> Result<(), String> {
    use super::accounts::{mode, Mode, ROLE_ADMIN};
    if mode(state).await != Mode::Accounts {
        return Ok(());
    }
    let Some(user_id) = actor.user_id.as_deref() else {
        return Ok(());
    };
    match state.user_store().await?.get(user_id).await {
        Ok(Some(u)) if u.role == ROLE_ADMIN => Ok(()),
        _ => Err("Only an administrator can create, change, delete or start schedules.".into()),
    }
}

/// Fields of a schedule an MCP call sets, onto `base`. Absent fields keep
/// their value, so `schedule_update` can change just the time.
pub(crate) fn schedule_request(
    base: super::schedules_routes::ScheduleRequest,
    args: &Value,
) -> super::schedules_routes::ScheduleRequest {
    let s = |k: &str| args.get(k).and_then(Value::as_str).map(str::to_string);
    super::schedules_routes::ScheduleRequest {
        name: s("name").unwrap_or(base.name),
        project: s("project").unwrap_or(base.project),
        workflow: s("workflow").unwrap_or(base.workflow),
        cron: s("cron").unwrap_or(base.cron),
        timezone: s("timezone").unwrap_or(base.timezone),
        task: s("task").unwrap_or(base.task),
        enabled: args
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(base.enabled),
        inputs: args
            .get("inputs")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or(base.inputs),
    }
}

/// Every tool this endpoint exposes, by name.
pub(crate) fn tool_names() -> Vec<String> {
    mcp_tools()
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_string))
        .collect()
}

/// `TEAM-123`: letters and digits, a hyphen, digits. Strict on purpose — the
/// identifier is matched against run titles, so anything looser would turn a
/// typo into a broad search.
fn is_issue_identifier(s: &str) -> bool {
    let Some((team, number)) = s.split_once('-') else {
        return false;
    };
    team.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && team.chars().all(|c| c.is_ascii_alphanumeric())
        && !number.is_empty()
        && number.chars().all(|c| c.is_ascii_digit())
}

/// Runs fired for an issue, the PR each one opened, and each PR's live state.
///
/// Answers "this issue has two PRs, which do I test?" — usually a run that
/// failed after opening its PR, then a rerun that opened another. A PR is
/// fetched once however many runs mention it (a `revise-pr` run names the PR
/// it revised).
pub(crate) async fn issue_prs(state: &Arc<RunsState>, issue: &str) -> Result<Value, String> {
    /// Enough for an issue's whole history; a cap so a malformed title
    /// convention can't turn this into a scan of every run.
    const MAX_RUNS: i64 = 20;
    let store = state.store().await?;
    let summaries = store
        .list_runs_for_issue(issue, MAX_RUNS)
        .await
        .map_err(|e| e.to_string())?;

    let mut runs = Vec::new();
    // PR url → (project whose token reads it, run ids that mention it), in
    // first-seen order so the newest run's PR comes first.
    let mut prs: Vec<(String, Option<String>, Vec<String>)> = Vec::new();
    for summary in summaries {
        let detail = store
            .get_run(&summary.id)
            .await
            .map_err(|e| e.to_string())?;
        let pr_url = detail.as_ref().and_then(super::runs_routes::extract_pr_url);
        let failed_node = detail.as_ref().and_then(|d| {
            d.nodes
                .iter()
                .find(|n| n.status == "failed")
                .map(|n| n.node_id.clone())
        });
        if let Some(url) = &pr_url {
            match prs.iter_mut().find(|(u, _, _)| u == url) {
                Some((_, _, ids)) => ids.push(summary.id.clone()),
                None => prs.push((
                    url.clone(),
                    summary.project.clone(),
                    vec![summary.id.clone()],
                )),
            }
        }
        runs.push(json!({
            "run_id": summary.id,
            "workflow": summary.workflow_name,
            "status": summary.status,
            "failed_node": failed_node,
            "started_at": summary.started_at,
            "ended_at": summary.ended_at,
            "project": summary.project,
            "pr_url": pr_url,
        }));
    }

    let mut out = Vec::new();
    for (url, project, run_ids) in prs {
        let token = match project.as_deref() {
            Some(p) => state.github_token_for_project(p).await,
            None => state.github_token().await,
        };
        let entry = match harness_sources::github::parse_pr_url(&url) {
            Some(pr) => match harness_sources::github::GithubClient::new(token)
                .pr_snapshot(&pr)
                .await
            {
                Ok(snap) => {
                    let mut v = serde_json::to_value(&snap).unwrap_or_default();
                    v["run_ids"] = json!(run_ids);
                    v
                }
                Err(e) => json!({ "url": url, "error": e.0, "run_ids": run_ids }),
            },
            None => json!({ "url": url, "error": "not a pull request URL", "run_ids": run_ids }),
        };
        out.push(entry);
    }
    Ok(json!({ "issue": issue, "runs": runs, "prs": out }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detail_with(nodes: &[(&str, &str, &str)]) -> harness_persist::RunDetail {
        harness_persist::RunDetail {
            run: harness_persist::RunSummary {
                id: "r1".into(),
                workflow_name: "idea-to-pr".into(),
                title: None,
                description: None,
                status: "failed".into(),
                project: None,
                node_count: nodes.len() as i32,
                recorded_at: chrono::Utc::now(),
                started_at: None,
                ended_at: None,
                ab_pair_id: None,
                ab_arm: None,
                ab_label: None,
                triggered_by: None,
                trigger_source: None,
                trigger_actor: None,
                trigger_id: None,
                inputs: None,
            },
            nodes: nodes
                .iter()
                .enumerate()
                .map(|(i, (id, status, output))| harness_persist::PersistedNode {
                    node_id: (*id).into(),
                    ordinal: i as i32,
                    status: (*status).into(),
                    provider: Some("claude".into()),
                    model: None,
                    output: (*output).into(),
                    iterations: 1,
                    converged: None,
                    note: None,
                    input_tokens: None,
                    output_tokens: None,
                    cache_read: None,
                    cache_write: None,
                    started_at: None,
                    ended_at: None,
                    artifact_content: Some("# plan".into()),
                    error_count: 0,
                })
                .collect(),
            graph: vec![],
        }
    }

    #[test]
    fn node_output_is_one_step_tailed() {
        let long: String = (1..=500).map(|i| format!("line {i}\n")).collect();
        let d = detail_with(&[("plan", "success", "ok"), ("implement", "failed", &long)]);

        let out = node_output(&d, "implement", 3, false).unwrap();
        assert_eq!(out["status"], "failed");
        assert_eq!(out["output"], "line 498\nline 499\nline 500");
        assert_eq!(out["total_lines"], 500);
        assert_eq!(out["truncated"], true);
        assert!(out.get("artifact").is_none());

        // 0 means all of it; the artifact only when asked.
        let all = node_output(&d, "plan", 0, true).unwrap();
        assert_eq!(all["output"], "ok");
        assert_eq!(all["truncated"], false);
        assert_eq!(all["artifact"], "# plan");

        // A wrong guess says what the steps are.
        let err = node_output(&d, "review", 10, false).unwrap_err();
        assert!(err.contains("plan, implement"), "{err}");
    }

    #[test]
    fn a_schedule_update_changes_only_what_it_names() {
        let base = crate::http::schedules_routes::ScheduleRequest {
            name: "Weekly INP".into(),
            project: "dilling-ecom".into(),
            workflow: "grafana-inp-report".into(),
            cron: "0 8 * * 1".into(),
            timezone: "Europe/Copenhagen".into(),
            task: "Report".into(),
            enabled: true,
            inputs: Default::default(),
        };
        let changed = schedule_request(base, &json!({ "cron": "0 7 * * 1", "enabled": false }));
        assert_eq!(changed.cron, "0 7 * * 1");
        assert!(!changed.enabled);
        assert_eq!(changed.name, "Weekly INP");
        assert_eq!(changed.timezone, "Europe/Copenhagen");
        assert_eq!(changed.task, "Report");
    }

    #[test]
    fn changing_a_schedule_waits_for_confirmation_in_the_chat() {
        for tool in SCHEDULE_TOOLS {
            let changes = !matches!(*tool, "schedule_list" | "schedule_preview");
            assert_eq!(NEEDS_CONFIRMATION.contains(tool), changes, "{tool}");
        }
    }

    #[test]
    fn issue_identifiers_are_team_hyphen_number() {
        for ok in ["ECOM-44", "ecom-44", "A1-2"] {
            assert!(is_issue_identifier(ok), "{ok}");
        }
        for bad in [
            "",
            "ECOM",
            "ECOM-",
            "-44",
            "1A-2",
            "ECOM-4x",
            "EC%-4",
            "ECOM-44 x",
        ] {
            assert!(!is_issue_identifier(bad), "{bad}");
        }
    }

    #[test]
    fn catalog_exposes_run_and_authoring_tools() {
        let tools = mcp_tools();
        let by_name = |n: &str| tools.iter().find(|t| t["name"] == n).cloned();

        for expected in [
            "run_trigger",
            "run_trigger_pair",
            "workflow_models",
            "run_list",
            "run_status",
            "run_node_output",
            "run_findings",
            "run_linear_claim",
            "run_activity_errors",
            "workflow_catalog",
            "workflow_create",
            "workflow_set_node",
            "workflow_set_ui",
            "workflow_connect",
            // Reading and diagnosing what triggers a run.
            "linear_states",
            "linear_bindings",
            "linear_check",
            // The library. An agent that can author a workflow should be able
            // to find one that already exists first.
            "library_list",
            "library_install",
            "library_uninstall",
            // Which of an issue's PRs to test, and what each changes.
            "issue_prs",
            "pr_status",
            "pr_diff",
            // Schedules, which the Schedules page manages.
            "schedule_list",
            "schedule_preview",
            "schedule_create",
            "schedule_update",
            "schedule_delete",
            "schedule_run_now",
            // Every kind of trigger, as the Triggers page shows them.
            "trigger_list",
            "trigger_save",
            "trigger_delete",
            // What recent runs suggest changing.
            "improvements_list",
            "improvements_act",
            // Whether learned facts and the loop guard are working.
            "facts_list",
            "guard_report",
        ] {
            assert!(by_name(expected).is_some(), "missing tool `{expected}`");
        }

        // Installing takes a slug; the local name is how a caller answers a
        // name conflict, so it must stay optional.
        let install = by_name("library_install").unwrap();
        let req = install["inputSchema"]["required"].as_array().unwrap();
        assert!(req.iter().any(|v| v == "slug"));
        assert!(!req.iter().any(|v| v == "name"));

        // run_trigger needs a project + the task spec; authoring tools are global.
        let trigger = by_name("run_trigger").unwrap();
        let req = trigger["inputSchema"]["required"].as_array().unwrap();
        assert!(req.iter().any(|v| v == "project"));
        assert!(req.iter().any(|v| v == "description"));

        // The A/B pair tool requires the swap target and both variants.
        let pair = by_name("run_trigger_pair").unwrap();
        let req = pair["inputSchema"]["required"].as_array().unwrap();
        for field in [
            "project",
            "description",
            "swap_from",
            "variant_a",
            "variant_b",
        ] {
            assert!(
                req.iter().any(|v| v == field),
                "pair tool missing required `{field}`"
            );
        }

        // Authoring tools are global — `workflow_catalog` takes no `project`.
        let catalog = by_name("workflow_catalog").unwrap();
        let has_project = catalog["inputSchema"]
            .get("required")
            .and_then(|v| v.as_array())
            .is_some_and(|r| r.iter().any(|v| v == "project"));
        assert!(!has_project, "authoring tools are global — no project arg");
    }

    #[test]
    fn jsonrpc_helpers_shape() {
        // A request (id present) gets a response; a notification (no id) doesn't.
        let ok = success(Some(json!(7)), json!({"a": 1})).unwrap();
        assert_eq!(ok["jsonrpc"], "2.0");
        assert_eq!(ok["id"], 7);
        assert_eq!(ok["result"]["a"], 1);
        assert!(success(None, json!({})).is_none());

        let e = error(Some(json!(1)), JSONRPC_METHOD_NOT_FOUND, "nope").unwrap();
        assert_eq!(e["error"]["code"], JSONRPC_METHOD_NOT_FOUND);
        assert_eq!(e["error"]["message"], "nope");

        // Tool results carry the MCP envelope.
        let r = to_result("hi", &json!({ "run_id": "x" }));
        assert_eq!(r["isError"], false);
        assert_eq!(r["structuredContent"]["run_id"], "x");
        assert_eq!(r["content"][0]["text"], "hi");
        assert_eq!(tool_error("boom")["isError"], true);
    }

    fn modern_params() -> Value {
        json!({ "_meta": {
            META_PROTOCOL_VERSION: MODERN_PROTOCOL_VERSION,
            META_CLIENT_CAPABILITIES: {},
            "io.modelcontextprotocol/clientInfo": { "name": "test", "version": "1" },
        } })
    }

    #[test]
    fn a_request_without_protocol_meta_is_the_initialize_protocol() {
        let headers = HeaderMap::new();
        assert_eq!(request_era("tools/list", &json!({}), &headers), Ok(false));
        // Other `_meta` (a progress token) does not make a request modern.
        let params = json!({ "_meta": { "progressToken": 1 } });
        assert_eq!(request_era("tools/call", &params, &headers), Ok(false));
        // An older client's header alone does not either.
        let mut old = HeaderMap::new();
        old.insert("mcp-protocol-version", "2025-06-18".parse().unwrap());
        assert_eq!(request_era("tools/list", &json!({}), &old), Ok(false));
        // server/discover only exists in the stateless protocol.
        let (status, code, ..) = request_era("server/discover", &json!({}), &headers).unwrap_err();
        assert_eq!(
            (status, code),
            (StatusCode::BAD_REQUEST, mcp_skills::INVALID_PARAMS)
        );
    }

    #[test]
    fn a_modern_request_is_checked_before_it_is_served() {
        let headers = HeaderMap::new();
        assert_eq!(
            request_era("server/discover", &modern_params(), &headers),
            Ok(true)
        );

        let mut params = modern_params();
        params["_meta"][META_PROTOCOL_VERSION] = json!("2099-01-01");
        let (status, code, _, data) = request_era("tools/list", &params, &headers).unwrap_err();
        assert_eq!(
            (status, code),
            (StatusCode::BAD_REQUEST, UNSUPPORTED_PROTOCOL_VERSION)
        );
        let data = data.unwrap();
        assert_eq!(data["supported"], json!([MODERN_PROTOCOL_VERSION]));
        assert_eq!(data["requested"], "2099-01-01");

        let mut params = modern_params();
        params["_meta"]
            .as_object_mut()
            .unwrap()
            .remove(META_CLIENT_CAPABILITIES);
        let (_, code, ..) = request_era("tools/list", &params, &headers).unwrap_err();
        assert_eq!(code, mcp_skills::INVALID_PARAMS);

        let mut wrong = HeaderMap::new();
        wrong.insert("mcp-method", "tools/call".parse().unwrap());
        let (_, code, ..) = request_era("tools/list", &modern_params(), &wrong).unwrap_err();
        assert_eq!(code, HEADER_MISMATCH);
        let mut right = HeaderMap::new();
        right.insert("mcp-method", "tools/list".parse().unwrap());
        right.insert(
            "mcp-protocol-version",
            MODERN_PROTOCOL_VERSION.parse().unwrap(),
        );
        assert_eq!(
            request_era("tools/list", &modern_params(), &right),
            Ok(true)
        );
    }

    #[test]
    fn discover_declares_the_skills_extension() {
        let (status, reply) = finish(
            Some(json!(1)),
            "server/discover",
            true,
            reply_to("server/discover", &modern_params(), true),
        );
        assert_eq!(status, StatusCode::OK);
        let r = &reply.unwrap()["result"];
        assert_eq!(r["resultType"], "complete");
        assert_eq!(r["supportedVersions"], json!([MODERN_PROTOCOL_VERSION]));
        assert!(
            r["capabilities"]["resources"].is_object(),
            "skills need resources"
        );
        assert!(r["capabilities"]["extensions"][mcp_skills::SKILLS_EXTENSION].is_object());
        assert_eq!(r["_meta"][META_SERVER_INFO]["name"], "harness");
        assert_eq!(r["cacheScope"], "private");
        assert!(r["ttlMs"].as_u64().unwrap() > 0);
    }

    #[test]
    fn skills_are_served_only_over_the_stateless_protocol() {
        let modern = finish(
            Some(json!(1)),
            "skills/list",
            true,
            reply_to("skills/list", &json!({}), true),
        );
        let r = &modern.1.unwrap()["result"];
        assert_eq!(r["skills"].as_array().unwrap().len(), 2);
        assert!(r["ttlMs"].is_u64());

        // A legacy client asking gets "method not found", with HTTP 200 as
        // before; a modern one asking for an unknown method gets a 404.
        let (status, reply) = finish(
            Some(json!(2)),
            "skills/list",
            false,
            reply_to("skills/list", &json!({}), false),
        );
        assert_eq!(status, StatusCode::OK);
        assert_eq!(reply.unwrap()["error"]["code"], JSONRPC_METHOD_NOT_FOUND);
        let (status, _) = finish(
            Some(json!(3)),
            "nope",
            true,
            reply_to("nope", &json!({}), true),
        );
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[test]
    fn legacy_replies_are_unchanged_apart_from_new_capabilities() {
        let (_, reply) = finish(
            Some(json!(1)),
            "initialize",
            false,
            reply_to(
                "initialize",
                &json!({ "protocolVersion": "2025-06-18" }),
                false,
            ),
        );
        let r = &reply.unwrap()["result"];
        assert_eq!(r["protocolVersion"], "2025-06-18");
        assert!(r["capabilities"]["prompts"].is_object());
        assert!(r["capabilities"]["resources"].is_object());
        assert!(r["capabilities"].get("extensions").is_none());

        let (_, reply) = finish(
            Some(json!(2)),
            "tools/list",
            false,
            reply_to("tools/list", &json!({}), false),
        );
        let r = &reply.unwrap()["result"];
        assert!(r.get("resultType").is_none() && r.get("ttlMs").is_none());
        // Prompts and resources work for every client.
        assert!(reply_to("prompts/list", &json!({}), false).is_ok());
        assert!(reply_to("resources/list", &json!({}), false).is_ok());
        // `initialize` is not part of the stateless protocol.
        assert!(reply_to("initialize", &json!({}), true).is_err());
    }
}

// ── Connecting an editor ─────────────────────────────────────────────────────

/// A project's teams and their columns, straight from Linear.
async fn linear_states(state: &Arc<RunsState>, project: &str) -> Result<Value, String> {
    let conn = super::linear_connections::resolve_for_project(state, project).await?;
    let client = super::linear_oauth::linear_client(state, &conn).await?;
    let discovery = client.discover().await.map_err(|e| e.0)?;
    Ok(serde_json::to_value(discovery.teams).unwrap_or_else(|_| json!([])))
}

/// This project's bindings, with statuses named rather than left as ids.
async fn linear_bindings(state: &Arc<RunsState>, project: &str) -> Result<Vec<Value>, String> {
    let store = state
        .linear_source_store()
        .await
        .map_err(|e| e.to_string())?;
    let all = store.list_all().await.map_err(|e| e.to_string())?;
    let mine: Vec<_> = all.into_iter().filter(|b| b.project == project).collect();
    // Best-effort: a binding list is still useful when Linear is unreachable, so
    // fall back to bare ids rather than failing the call.
    let names = super::linear_diagnose::state_names(state, project)
        .await
        .unwrap_or_default();
    let show = |id: Option<&str>| -> Value {
        match id {
            Some(id) => json!(names.get(id).cloned().unwrap_or_else(|| id.to_string())),
            None => Value::Null,
        }
    };
    Ok(mine
        .iter()
        .map(|b| {
            json!({
                "workflow": b.workflow,
                "team": b.team_name,
                // Only issues in this Linear project of the team; null = all.
                "linear_project": b.linear_project_name.as_deref().or(b.linear_project_id.as_deref()),
                "claims_from": show(Some(&b.source_state_id)),
                // Also claims issues with this label and no delegate; null =
                // only issues delegated to the app.
                "trigger_label": b.trigger_label,
                "in_progress": show(b.in_progress_state_id.as_deref()),
                "review": show(b.review_state_id.as_deref()),
                "ready": show(b.ready_state_id.as_deref()),
                "piece_ready": show(b.piece_ready_state_id.as_deref()),
                "base_branch": b.base_branch,
                "enabled": b.enabled,
                "live": b.live,
                "max_concurrent_runs": b.max_concurrent_runs,
            })
        })
        .collect())
}

/// Tools this endpoint exposes, grouped as the settings page lists them.
const RUN_TOOLS: &[&str] = &[
    "run_trigger",
    "run_trigger_pair",
    "run_list",
    "run_status",
    "run_node_output",
    "run_findings",
    "issue_prs",
    "pr_status",
    "pr_diff",
];

/// Characters of diff one `pr_diff` call returns before it lists the rest by
/// name. A typical harness PR is well under it; a sweeping one is read a
/// folder at a time.
const PR_DIFF_BUDGET: usize = 60_000;
/// Reading and diagnosing what triggers a run, and handing an issue to its
/// triggers instead of starting a run.
const LINEAR_TOOLS: &[&str] = &[
    "linear_states",
    "linear_bindings",
    "linear_check",
    "linear_request_changes",
];
/// Workflows run on a cron schedule (the Schedules page).
const SCHEDULE_TOOLS: &[&str] = &[
    "schedule_list",
    "schedule_preview",
    "schedule_create",
    "schedule_update",
    "schedule_delete",
    "schedule_run_now",
];
const AUTHORING_TOOLS: &[&str] = &[
    "workflow_list",
    "workflow_get",
    "workflow_create",
    "workflow_save",
    "workflow_validate",
    "workflow_set_node",
    "workflow_remove_node",
    "workflow_connect",
    "workflow_set_ui",
    "workflow_delete",
    "workflow_trash",
    "workflow_restore",
    "workflow_versions",
    "workflow_restore_version",
    "workflow_catalog",
    "workflow_models",
    // The library is part of authoring: reaching for an existing workflow is
    // usually better than writing a near-duplicate of one.
    "library_list",
    "library_install",
    "library_uninstall",
];

fn connection_body(state: &Arc<RunsState>, token: Option<String>) -> Value {
    json!({
        // `None` when no public URL is configured — the page says so rather
        // than rendering a snippet that would not work.
        "endpoint": state.public_url().map(|b| format!("{b}/mcp")),
        "token": token,
        // True when the endpoint is reachable without any credential, which is
        // worth saying out loud on the page.
        "unauthenticated": token.is_none() && state.api_token().is_none(),
        "run_tools": RUN_TOOLS,
        "linear_tools": LINEAR_TOOLS,
        "schedule_tools": SCHEDULE_TOOLS,
        "trigger_tools": super::trigger_tools::TRIGGER_TOOLS,
        "improvement_tools": super::improvements_routes::IMPROVEMENT_TOOLS
            .iter()
            .chain(super::facts_routes::FACT_TOOLS)
            .collect::<Vec<_>>(),
        "authoring_tools": AUTHORING_TOOLS,
    })
}

/// `GET /api/mcp/connection` — everything needed to connect an editor.
///
/// Returns the key in plaintext: the page's whole job is to hand over a snippet
/// you can paste. It sits behind the normal middleware, so in a deployment with
/// a shared token you already had to authenticate to get here.
pub async fn connection(Extension(state): Extension<Arc<RunsState>>) -> Response {
    let token = mcp_key::ensure(&state).await;
    Json(connection_body(&state, token)).into_response()
}

/// `POST /api/mcp/connection` — replace the key.
pub async fn regenerate_connection(Extension(state): Extension<Arc<RunsState>>) -> Response {
    match mcp_key::regenerate(&state).await {
        Ok(token) => Json(connection_body(&state, Some(token))).into_response(),
        Err(e) => (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "error": e }))).into_response(),
    }
}
