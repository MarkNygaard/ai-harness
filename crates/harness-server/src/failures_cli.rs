//! `harness failures` — the failed steps of the run this step belongs to.
//!
//! For a step that reports a failure: it runs after something upstream failed
//! (`trigger_rule: one_failed`) and wants to say which step it was and why.
//! Uses the run's grant like `harness linear` (see [`crate::linear_cli`]), so a
//! step only ever reads its own run.

/// Ask the server for this run's failed steps, as JSON.
pub async fn list() -> Result<String, String> {
    crate::linear_cli::ask("/api/run/failures", &serde_json::json!({})).await
}
