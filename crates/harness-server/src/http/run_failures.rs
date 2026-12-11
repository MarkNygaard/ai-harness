//! **Which steps of this run failed, and why**, for a step that reports it.
//!
//! A workflow that marks its Linear issue on failure could only say "this run
//! failed, see the run". The failed step's note and the end of its output are
//! what a person needs, and they are on the run record, which a step can't
//! read: the run API wants a session or an API token, and a run holds neither.
//! One deployment curled its own server's port to get them. This hands a run
//! its own failed steps, authorised by its grant, so it can only ever read
//! itself.

use std::sync::Arc;

use axum::extract::Extension;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;

use super::run_linear_routes::grant;
use super::runs_routes::RunsState;

/// The last lines of a failed step's output that are handed back. Enough to
/// show the error; a step's full output can be megabytes.
const TAIL_LINES: usize = 6;
const TAIL_LINE_CHARS: usize = 300;

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({ "error": msg.into() }))).into_response()
}

/// One failed step, as a report shows it.
#[derive(Debug, Serialize, PartialEq)]
pub struct FailedStep {
    pub node: String,
    /// The runner's own one-line account (exit code, timeout, empty reply).
    pub note: Option<String>,
    /// The last non-empty lines of the step's output.
    pub tail: String,
    /// A plain sentence on the likely cause, when it is one of the common ones
    /// a person can act on without opening the run.
    pub cause: Option<&'static str>,
}

/// The last few non-empty lines of `output`, each cut to a readable length.
fn tail(output: &str) -> String {
    let lines: Vec<&str> = output.lines().filter(|l| !l.trim().is_empty()).collect();
    let start = lines.len().saturating_sub(TAIL_LINES);
    lines[start..]
        .iter()
        .map(|l| l.chars().take(TAIL_LINE_CHARS).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The likely cause of a failure, from what the step and the runner said.
///
/// Only causes that are not the issue's fault and that change what a person
/// does next: retry later, raise a limit, check the provider. Anything else is
/// left to the note and the output, rather than guessed at.
fn likely_cause(note: &str, output: &str) -> Option<&'static str> {
    let text = format!("{note}\n{output}").to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| text.contains(n));
    if has(&[
        "tokens in/out=0/0",
        "text=0b",
        "insufficient_quota",
        "quota exceeded",
        "credit balance",
        "usage limit",
    ]) {
        Some(
            "The AI model returned nothing, which usually means the provider was out of \
             credits, at a usage limit, or down. Nothing is wrong with the issue.",
        )
    } else if has(&["rate limit", "rate_limit", " 429", "too many requests"]) {
        Some("The AI provider rate-limited the run.")
    } else if has(&["timed out", "timeout"]) {
        Some("The step ran out of time.")
    } else if has(&["not a git repository"]) {
        Some("The run's checkout of the repository was missing or broken.")
    } else {
        None
    }
}

/// The failed steps of a run, in the order they ran.
pub(crate) fn failed_steps(nodes: &[harness_persist::PersistedNode]) -> Vec<FailedStep> {
    nodes
        .iter()
        .filter(|n| n.status == "failed")
        .map(|n| {
            let note = n.note.clone().filter(|s| !s.trim().is_empty());
            FailedStep {
                node: n.node_id.clone(),
                cause: likely_cause(note.as_deref().unwrap_or(""), &n.output),
                tail: tail(&n.output),
                note,
            }
        })
        .collect()
}

/// `POST /api/run/failures` — the failed steps of the run this grant belongs to.
pub async fn failures(Extension(state): Extension<Arc<RunsState>>, headers: HeaderMap) -> Response {
    let g = match grant(&headers) {
        Ok(g) => g,
        Err((s, m)) => return err(s, m),
    };
    let store = match state.store().await {
        Ok(s) => s,
        Err(m) => return err(StatusCode::SERVICE_UNAVAILABLE, m),
    };
    match store.get_run(&g.run_id).await {
        Ok(Some(mut detail)) => {
            detail.nodes.sort_by_key(|n| (n.ended_at, n.ordinal));
            Json(serde_json::json!({
                "run_id": g.run_id,
                "failed": failed_steps(&detail.nodes),
            }))
            .into_response()
        }
        Ok(None) => err(
            StatusCode::NOT_FOUND,
            format!("run {} is not recorded yet", g.run_id),
        ),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(
        id: &str,
        status: &str,
        note: Option<&str>,
        output: &str,
    ) -> harness_persist::PersistedNode {
        harness_persist::PersistedNode {
            node_id: id.into(),
            ordinal: 0,
            status: status.into(),
            provider: None,
            model: None,
            output: output.into(),
            iterations: 1,
            converged: None,
            note: note.map(str::to_string),
            input_tokens: None,
            output_tokens: None,
            cache_read: None,
            cache_write: None,
            started_at: None,
            ended_at: None,
            artifact_content: None,
            error_count: 0,
        }
    }

    #[test]
    fn only_failed_steps_are_reported_with_the_end_of_their_output() {
        let long: String = (1..=20).map(|i| format!("line {i}\n\n")).collect();
        let nodes = [
            node("explore", "success", None, "fine"),
            node("validate", "failed", Some("exit=1"), &long),
            node(
                "finalize-pr",
                "skipped",
                Some("dependencies not satisfied"),
                "",
            ),
        ];
        let failed = failed_steps(&nodes);
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].node, "validate");
        assert_eq!(failed[0].note.as_deref(), Some("exit=1"));
        assert_eq!(
            failed[0].tail, "line 15\nline 16\nline 17\nline 18\nline 19\nline 20",
            "the last lines, blank ones dropped"
        );
        assert_eq!(
            failed[0].cause, None,
            "an ordinary failure is not guessed at"
        );
    }

    #[test]
    fn a_blank_note_is_no_note_and_long_lines_are_cut() {
        let wide = "x".repeat(1000);
        let failed = failed_steps(&[node("build", "failed", Some("  "), &wide)]);
        assert_eq!(failed[0].note, None);
        assert_eq!(failed[0].tail.chars().count(), TAIL_LINE_CHARS);
    }

    #[test]
    fn the_common_causes_a_person_can_act_on_are_named() {
        let cause = |note: &str, out: &str| likely_cause(note, out).unwrap_or("");
        assert!(cause("tokens in/out=0/0", "").contains("out of credits"));
        assert!(cause("", "Error: insufficient_quota").contains("out of credits"));
        assert!(cause("", "HTTP 429 Too Many Requests").contains("rate-limited"));
        assert!(cause("step timed out after 600s", "").contains("out of time"));
        assert!(cause("", "fatal: not a git repository").contains("checkout"));
        assert_eq!(
            likely_cause("exit=1", "error[E0308]: mismatched types"),
            None
        );
    }
}
