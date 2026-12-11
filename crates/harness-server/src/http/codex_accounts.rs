//! **Several ChatGPT subscriptions.**
//!
//! Each "Connect ChatGPT" sign-in is an account. The first is stored as the
//! `codex` credential, as a harness with one subscription always had it; each
//! further one as `codex:<id>`. Every account's tokens are also imported into
//! omp, which backs the `openai-codex/*` models.
//!
//! Unlike Claude, choosing between accounts is not the harness's job: omp keeps
//! every login for a provider side by side, keyed by the ChatGPT account, and
//! ranks and rotates them itself, moving to another when one reaches its
//! limit. So this module only keeps the harness's records and omp's logins in
//! step: signing in again as an account already here refreshes it rather than
//! adding a duplicate, and removing one disables only that account's login in
//! omp (`agent.db`, the way omp's own logout marks a row), not the others.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{Extension, Path as AxumPath};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use harness_persist::CredentialStore;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::accounts::AdminOnly;
use super::runs_routes::RunsState;

/// The first account's id; its credential row is plain `codex`.
pub(crate) const DEFAULT_ID: &str = "default";
const KEY: &str = "codex";
const KEY_PREFIX: &str = "codex:";
/// omp's provider for ChatGPT-subscription models.
const OMP_PROVIDER: &str = "openai-codex";

/// One connected ChatGPT subscription.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct CodexAccount {
    pub id: String,
    pub label: String,
    /// The email the account signed in with.
    pub email: Option<String>,
    /// The ChatGPT plan, e.g. `plus`, `pro`, `team`.
    pub plan: Option<String>,
    /// The ChatGPT account (workspace) id: what omp tells logins apart by.
    pub account_id: Option<String>,
    /// Whether omp holds an active login for it.
    pub connected: bool,
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/home/harness"))
}

fn agent_db() -> PathBuf {
    home_dir().join(".omp").join("agent").join("agent.db")
}

/// An external auth broker holds omp's logins instead of the local `agent.db`.
fn external_broker() -> Option<String> {
    std::env::var("OMP_AUTH_BROKER_URL")
        .ok()
        .filter(|s| !s.is_empty())
}

/// The credential row an account id lives under.
pub(crate) fn key_for(id: &str) -> String {
    if id == DEFAULT_ID {
        KEY.to_string()
    } else {
        format!("{KEY_PREFIX}{id}")
    }
}

/// The account id a credential row belongs to, if it is a ChatGPT account.
pub(crate) fn id_for_key(key: &str) -> Option<String> {
    if key == KEY {
        return Some(DEFAULT_ID.to_string());
    }
    key.strip_prefix(KEY_PREFIX)
        .filter(|id| valid_id(id))
        .map(str::to_string)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 40
        && id != DEFAULT_ID
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// The `tokens` object of a stored `auth_json`.
fn tokens(fields: &BTreeMap<String, String>) -> Option<serde_json::Value> {
    let auth: serde_json::Value = serde_json::from_str(fields.get("auth_json")?).ok()?;
    auth.get("tokens").cloned()
}

fn token_str(tokens: &serde_json::Value, name: &str) -> Option<String> {
    tokens
        .get(name)?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The ChatGPT account id a credential row is for.
fn account_id_of(fields: &BTreeMap<String, String>) -> Option<String> {
    fields
        .get("account_id")
        .filter(|s| !s.is_empty())
        .cloned()
        .or_else(|| tokens(fields).and_then(|t| token_str(&t, "account_id")))
}

/// An account as its credential row describes it. `active` is the set of
/// ChatGPT account ids omp holds a live login for, when it could be read.
fn account_from(
    id: String,
    fields: &BTreeMap<String, String>,
    active: Option<&HashSet<String>>,
) -> CodexAccount {
    let toks = tokens(fields);
    let id_token = toks.as_ref().and_then(|t| token_str(t, "id_token"));
    let email = id_token
        .as_deref()
        .and_then(|t| super::codex_routes::jwt_claim_str(t, "email"));
    let plan = id_token
        .as_deref()
        .and_then(super::codex_routes::plan_from_jwt)
        .or_else(|| {
            toks.as_ref()
                .and_then(|t| token_str(t, "access_token"))
                .as_deref()
                .and_then(super::codex_routes::plan_from_jwt)
        });
    let account_id = account_id_of(fields);
    let connected = match (active, &account_id) {
        (Some(active), Some(a)) => active.contains(a),
        // Without omp's view, having tokens on record is the best we know.
        (None, _) => toks.is_some(),
        (Some(_), None) => false,
    };
    let label = fields
        .get("label")
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .or_else(|| email.clone())
        .unwrap_or_else(|| "ChatGPT".to_string());
    CodexAccount {
        id,
        label,
        email,
        plan,
        account_id,
        connected,
    }
}

/// The ChatGPT account ids omp holds an active login for. `None` when that
/// can't be read here: no `agent.db` yet, or an external broker keeps them.
pub(crate) async fn active_omp_accounts() -> Option<HashSet<String>> {
    if external_broker().is_some() {
        return None;
    }
    active_in(&agent_db()).await
}

async fn active_in(path: &std::path::Path) -> Option<HashSet<String>> {
    if !path.is_file() {
        return None;
    }
    let opts = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(path)
        .read_only(true);
    let pool = sqlx::SqlitePool::connect_with(opts).await.ok()?;
    let rows: Vec<(Option<String>,)> = sqlx::query_as(
        "SELECT json_extract(data, '$.accountId') FROM auth_credentials \
         WHERE provider = ? AND disabled_cause IS NULL",
    )
    .bind(OMP_PROVIDER)
    .fetch_all(&pool)
    .await
    .ok()?;
    pool.close().await;
    Some(rows.into_iter().filter_map(|(a,)| a).collect())
}

/// Disable omp's login for one ChatGPT account, as omp's own logout does:
/// the row stays, marked with why. The other accounts' logins are untouched.
async fn disable_omp_login(account_id: &str) -> Result<u64, String> {
    disable_in(&agent_db(), account_id).await
}

async fn disable_in(path: &std::path::Path, account_id: &str) -> Result<u64, String> {
    if !path.is_file() {
        return Ok(0);
    }
    let opts = sqlx::sqlite::SqliteConnectOptions::new().filename(path);
    let pool = sqlx::SqlitePool::connect_with(opts)
        .await
        .map_err(|e| format!("open agent.db: {e}"))?;
    let done = sqlx::query(
        "UPDATE auth_credentials SET disabled_cause = 'removed in the harness', \
         updated_at = CAST(strftime('%s','now') AS INTEGER) \
         WHERE provider = ? AND disabled_cause IS NULL \
         AND json_extract(data, '$.accountId') = ?",
    )
    .bind(OMP_PROVIDER)
    .bind(account_id)
    .execute(&pool)
    .await
    .map_err(|e| format!("agent.db update: {e}"))?;
    pool.close().await;
    Ok(done.rows_affected())
}

/// Every ChatGPT account, the first one first.
pub(crate) async fn list(store: &CredentialStore) -> Vec<CodexAccount> {
    let active = active_omp_accounts().await;
    let keys = store.list_configured().await.unwrap_or_default();
    let mut out = Vec::new();
    for key in std::iter::once(KEY.to_string()).chain(keys.into_iter().filter(|k| k != KEY)) {
        let Some(id) = id_for_key(&key) else {
            continue;
        };
        let Some(fields) = store.get(&key).await.ok().flatten() else {
            continue;
        };
        // A row with neither tokens nor a name is not an account.
        let named = fields.get("label").is_some_and(|l| !l.trim().is_empty());
        if tokens(&fields).is_none() && !named {
            continue;
        }
        out.push(account_from(id, &fields, active.as_ref()));
    }
    out
}

/// The credential row a sign-in as `account_id` belongs in: the account
/// already on record for it, else the first row while it is empty, else a
/// new one.
pub(crate) async fn row_for_sign_in(store: &CredentialStore, account_id: &str) -> String {
    let keys = store.list_configured().await.unwrap_or_default();
    let mut first_free = true;
    for key in keys {
        if id_for_key(&key).is_none() {
            continue;
        }
        let fields = store.get(&key).await.ok().flatten().unwrap_or_default();
        if account_id_of(&fields).as_deref() == Some(account_id) {
            return key;
        }
        if key == KEY && tokens(&fields).is_some() {
            first_free = false;
        }
    }
    if first_free {
        KEY.to_string()
    } else {
        let id = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
        key_for(&id)
    }
}

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

/// `GET /api/codex-accounts` — every ChatGPT account.
pub async fn list_accounts(Extension(state): Extension<Arc<RunsState>>) -> Response {
    let store = match state.cred_store().await {
        Ok(s) => s,
        Err(e) => return err(StatusCode::SERVICE_UNAVAILABLE, e),
    };
    Json(json!({ "accounts": list(store).await })).into_response()
}

#[derive(Debug, Deserialize)]
pub struct AccountUpdate {
    pub label: String,
}

/// `PATCH /api/codex-accounts/{id}` — rename it.
pub async fn update_account(
    _: AdminOnly,
    Extension(state): Extension<Arc<RunsState>>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<AccountUpdate>,
) -> Response {
    if id != DEFAULT_ID && !valid_id(&id) {
        return err(StatusCode::NOT_FOUND, "no such account");
    }
    let label = req.label.trim();
    if label.is_empty() {
        return err(StatusCode::BAD_REQUEST, "an account needs a name");
    }
    let store = match state.cred_store().await {
        Ok(s) => s,
        Err(e) => return err(StatusCode::SERVICE_UNAVAILABLE, e),
    };
    let fields = BTreeMap::from([("label".to_string(), label.to_string())]);
    match store.set(&key_for(&id), &fields).await {
        Ok(()) => Json(json!({ "saved": true })).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `DELETE /api/codex-accounts/{id}` — remove an account: its record here and
/// its login in omp. Any account may go, the first included.
pub async fn delete_account(
    _: AdminOnly,
    Extension(state): Extension<Arc<RunsState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if id != DEFAULT_ID && !valid_id(&id) {
        return err(StatusCode::NOT_FOUND, "no such account");
    }
    let store = match state.cred_store().await {
        Ok(s) => s,
        Err(e) => return err(StatusCode::SERVICE_UNAVAILABLE, e),
    };
    let key = key_for(&id);
    let fields = store.get(&key).await.ok().flatten().unwrap_or_default();
    // Disable omp's login first: if that fails, the record stays and the
    // account still shows, rather than a login running on that nothing lists.
    let note = match (account_id_of(&fields), external_broker()) {
        (Some(_), Some(url)) => Some(format!(
            "Removed here. Its login is kept by the auth broker at {url}; remove it there."
        )),
        (Some(account), None) => match disable_omp_login(&account).await {
            Ok(_) => None,
            Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e),
        },
        (None, _) => None,
    };
    // The first row also carries the provider's settings (the dashboard card
    // toggle), so only the account's fields are blanked (`set` merges); a
    // blank row is not listed as an account.
    let removed = if id == DEFAULT_ID {
        let cleared = ["auth_json", "account_id", "label"]
            .into_iter()
            .map(|f| (f.to_string(), String::new()))
            .collect();
        store.set(&key, &cleared).await
    } else {
        store.delete(&key).await
    };
    if let Err(e) = removed {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    super::usage_routes::invalidate_cache().await;
    Json(json!({ "removed": true, "note": note })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth_json(account: &str) -> String {
        json!({ "tokens": { "account_id": account, "access_token": "a", "refresh_token": "r", "id_token": "x" } })
            .to_string()
    }

    #[test]
    fn keys_and_ids_round_trip() {
        assert_eq!(key_for(DEFAULT_ID), "codex");
        assert_eq!(key_for("ab12"), "codex:ab12");
        assert_eq!(id_for_key("codex").as_deref(), Some(DEFAULT_ID));
        assert_eq!(id_for_key("codex:ab12").as_deref(), Some("ab12"));
        assert_eq!(id_for_key("codex:../x"), None);
        assert_eq!(id_for_key("claude:ab12"), None);
    }

    #[test]
    fn connected_follows_omp_when_omp_can_be_read() {
        let fields = BTreeMap::from([("auth_json".to_string(), auth_json("acct-1"))]);
        let live = HashSet::from(["acct-1".to_string()]);
        let gone = HashSet::new();
        assert!(account_from("default".into(), &fields, Some(&live)).connected);
        assert!(!account_from("default".into(), &fields, Some(&gone)).connected);
        // Without omp's view, tokens on record count.
        assert!(account_from("default".into(), &fields, None).connected);
    }

    #[test]
    fn label_falls_back_to_a_name() {
        let fields = BTreeMap::from([("auth_json".to_string(), auth_json("acct-1"))]);
        assert_eq!(
            account_from("default".into(), &fields, None).label,
            "ChatGPT"
        );
        let named = BTreeMap::from([
            ("auth_json".to_string(), auth_json("acct-1")),
            ("label".to_string(), " Work ".to_string()),
        ]);
        let a = account_from("ab12".into(), &named, None);
        assert_eq!(a.label, "Work");
        assert_eq!(a.account_id.as_deref(), Some("acct-1"));
    }

    /// omp's table, with one login per ChatGPT account and one for another
    /// provider.
    async fn agent_db_with(rows: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.db");
        let opts = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);
        let pool = sqlx::SqlitePool::connect_with(opts).await.unwrap();
        sqlx::query(
            "CREATE TABLE auth_credentials (id INTEGER PRIMARY KEY AUTOINCREMENT, \
             provider TEXT NOT NULL, credential_type TEXT NOT NULL, data TEXT NOT NULL, \
             disabled_cause TEXT DEFAULT NULL, identity_key TEXT DEFAULT NULL, \
             created_at INTEGER NOT NULL DEFAULT 0, updated_at INTEGER NOT NULL DEFAULT 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        for (provider, account) in rows {
            sqlx::query(
                "INSERT INTO auth_credentials (provider, credential_type, data) VALUES (?, 'oauth', ?)",
            )
            .bind(provider)
            .bind(json!({ "access": "a", "refresh": "r", "accountId": account }).to_string())
            .execute(&pool)
            .await
            .unwrap();
        }
        pool.close().await;
        (dir, path)
    }

    #[tokio::test]
    async fn removing_one_account_leaves_the_other_logins() {
        let (_dir, path) = agent_db_with(&[
            ("openai-codex", "acct-1"),
            ("openai-codex", "acct-2"),
            ("kimi-code", "acct-1"),
        ])
        .await;
        assert_eq!(
            active_in(&path).await.unwrap(),
            HashSet::from(["acct-1".to_string(), "acct-2".to_string()])
        );
        assert_eq!(disable_in(&path, "acct-1").await.unwrap(), 1);
        assert_eq!(
            active_in(&path).await.unwrap(),
            HashSet::from(["acct-2".to_string()])
        );
        // Again: nothing left to disable.
        assert_eq!(disable_in(&path, "acct-1").await.unwrap(), 0);
        // The Kimi login with the same id is another provider's: untouched.
        let pool = sqlx::SqlitePool::connect_with(
            sqlx::sqlite::SqliteConnectOptions::new().filename(&path),
        )
        .await
        .unwrap();
        let (live,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM auth_credentials WHERE provider = 'kimi-code' AND disabled_cause IS NULL",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(live, 1);
    }

    #[tokio::test]
    async fn no_agent_db_means_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("agent.db");
        assert!(active_in(&missing).await.is_none());
        assert_eq!(disable_in(&missing, "x").await.unwrap(), 0);
    }

    #[test]
    fn account_id_prefers_the_plain_field() {
        let fields = BTreeMap::from([
            ("auth_json".to_string(), auth_json("from-tokens")),
            ("account_id".to_string(), "plain".to_string()),
        ]);
        assert_eq!(account_id_of(&fields).as_deref(), Some("plain"));
    }
}
