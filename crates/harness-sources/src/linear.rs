//! Linear GraphQL client — read-only discovery + issue preview (Slice 1).
//!
//! Auth is either an **OAuth access token** from an `actor=app` install (sent as
//! `Bearer …`, so Linear attributes writes to the application) or a legacy
//! **personal API key** (sent verbatim, which attributes every write to the
//! human who minted the key) — see [`LinearAuth`]. Parsing is split from the
//! HTTP call so the response shaping is unit-tested with fixtures (no mock
//! server), matching the `intake/github_issues` pattern.

use serde::{Deserialize, Serialize};

const LINEAR_GRAPHQL_URL: &str = "https://api.linear.app/graphql";

#[derive(Debug, thiserror::Error)]
#[error("linear: {0}")]
pub struct LinearError(pub String);

// ── Public, clean types (Serialize → these are what the API returns) ─────────

/// A Linear workspace's teams + their states and labels — the dropdown data for
/// the trigger block.
#[derive(Debug, Clone, Serialize)]
pub struct Discovery {
    pub teams: Vec<Team>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Team {
    pub id: String,
    pub name: String,
    pub key: String,
    pub states: Vec<WorkflowState>,
    pub labels: Vec<Label>,
}

/// A workflow state (column). `kind` is Linear's state type — one of
/// `triage` / `backlog` / `unstarted` / `started` / `completed` / `canceled` —
/// which the UI uses to order/group the status pickers.
#[derive(Debug, Clone, Serialize)]
pub struct WorkflowState {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub position: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Label {
    pub id: String,
    pub name: String,
}

/// A Linear project inside a team — what a binding can be narrowed to, so two
/// harness projects can share one Linear team.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LinearProject {
    pub id: String,
    pub name: String,
}

/// The Linear workspace a credential belongs to — recorded at connect time so
/// the UI can name what it's talking to.
#[derive(Debug, Clone, Serialize)]
pub struct Workspace {
    pub id: String,
    pub name: String,
    /// The workspace's URL slug (`linear.app/<url_key>/…`).
    pub url_key: String,
}

/// A newly created issue — the fields surfaced back to the caller.
#[derive(Debug, Clone, Serialize)]
pub struct CreatedIssue {
    pub id: String,
    pub identifier: String,
    pub url: String,
}

/// An issue matched by a preview filter.
#[derive(Debug, Clone, Serialize)]
pub struct Issue {
    /// Linear internal id (used for state/comment mutations).
    pub id: String,
    pub identifier: String,
    pub title: String,
    pub url: String,
    /// Issue description (markdown) — the task spec fed to the fired run.
    pub body: Option<String>,
    pub labels: Vec<String>,
}
/// A sub-issue of an epic, in board order.
///
/// Ordered because the epic orchestrator builds them one at a time and has to
/// know which is next; `state` because the board *is* the progress ledger, so
/// "which column is this in" is the only record of what has been done.
#[derive(Debug, Clone, Serialize)]
pub struct SubIssue {
    /// Linear internal id (what mutations take).
    pub id: String,
    /// Human identifier, e.g. `AIH-12`.
    pub identifier: String,
    pub title: String,
    pub url: String,
    /// Acceptance criteria live in the body — the supervisor grades against it.
    pub body: Option<String>,
    /// Workflow state id, for moving it on.
    pub state_id: String,
    /// Workflow state name, e.g. `Queued`.
    pub state: String,
    /// Linear's own category for that state: `backlog`, `unstarted`, `started`,
    /// `completed` or `canceled`.
    ///
    /// What makes "which piece has not begun" answerable without configuration.
    /// A name is whatever somebody typed; the type is what Linear means by it.
    pub state_type: String,
    pub labels: Vec<String>,
    /// When this piece reached a completed status, if it has.
    ///
    /// The order pieces were *built* in, which `sortOrder` stops being: Linear
    /// reassigns it when an issue is moved between columns, so by the time an
    /// epic finishes it reflects where the cards ended up on the board rather
    /// than what happened first.
    pub completed_at: Option<String>,
    /// Build order: the piece's place in the epic's own sub-issue list, top
    /// first. Falls back to its board position (`sortOrder`) only when Linear
    /// gives no sub-issue order for every piece.
    pub sort_order: f64,
}

/// A comment on a Linear issue (reviewer feedback fed to `revise-task`, and
/// what `harness linear comments` prints).
#[derive(Debug, Clone, Default, Serialize)]
pub struct Comment {
    /// Linear's id for the comment.
    pub id: String,
    /// Display name of the author, or "unknown" if absent.
    pub author: String,
    /// Written by the account the harness authenticates as: its own plans,
    /// summaries and status notes, never reviewer feedback. Matched on
    /// Linear's `isMe`, because the app's display name varies per install.
    #[serde(rename = "is_harness")]
    pub by_harness: bool,
    /// ISO-8601 creation timestamp (Linear `createdAt`).
    pub created_at: String,
    /// The comment this one replies to; `None` for a top-level comment.
    pub parent_id: Option<String>,
    /// Markdown body of the comment.
    pub body: String,
}

/// Something linked to an issue under **Resources**: a Sentry issue, a pull
/// request, a Figma file. Integrations put their link here rather than in the
/// description — Sentry's leaves the description empty — so a run that only
/// reads the description never sees it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LinkedResource {
    pub title: String,
    /// Integrations' extra line (Sentry's "First seen 24 minutes ago").
    pub subtitle: Option<String>,
    pub url: String,
    /// Which integration attached it (`sentry`, `github`, …), when Linear says.
    pub source: Option<String>,
}

/// The `## Linked resources` section of a run's task, or `None` when there are
/// none worth listing. `skip_prefix` drops links that point back at the
/// harness itself (its own "ai-harness run" attachment).
pub fn linked_resources_section(
    resources: &[LinkedResource],
    skip_prefix: Option<&str>,
) -> Option<String> {
    let listed: Vec<String> = resources
        .iter()
        .filter(|r| !skip_prefix.is_some_and(|p| !p.is_empty() && r.url.starts_with(p)))
        .map(|r| {
            let mut line = format!("- [{}]({})", r.title, r.url);
            if let Some(s) = r.source.as_deref().filter(|s| !s.is_empty()) {
                line.push_str(&format!(" — {s}"));
            }
            if let Some(s) = r.subtitle.as_deref().filter(|s| !s.is_empty()) {
                line.push_str(&format!(" ({s})"));
            }
            line
        })
        .collect();
    (!listed.is_empty()).then(|| {
        format!(
            "## Linked resources\n\nAttached to the issue in Linear (e.g. by an integration \
             such as Sentry):\n\n{}",
            listed.join("\n")
        )
    })
}

// ── GraphQL wire types (private) ─────────────────────────────────────────────

#[derive(Deserialize)]
struct Conn<T> {
    #[serde(default = "Vec::new")]
    nodes: Vec<T>,
}

#[derive(Deserialize)]
struct DiscoveryData {
    teams: Conn<TeamNode>,
}

#[derive(Deserialize)]
struct TeamNode {
    id: String,
    name: String,
    key: String,
    states: Conn<StateNode>,
    labels: Conn<LabelNode>,
}

#[derive(Deserialize)]
struct StateNode {
    id: String,
    name: String,
    #[serde(rename = "type")]
    kind: String,
    position: f64,
}

#[derive(Deserialize)]
struct LabelNode {
    id: String,
    name: String,
}

#[derive(Deserialize)]
struct OrganizationData {
    organization: OrganizationNode,
}

#[derive(Deserialize)]
struct OrganizationNode {
    id: String,
    name: String,
    #[serde(rename = "urlKey")]
    url_key: String,
}

#[derive(Deserialize)]
struct IssuesData {
    issues: Conn<IssueNode>,
}

#[derive(Deserialize)]
struct IssueNode {
    id: String,
    identifier: String,
    title: String,
    url: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    labels: Option<Conn<IssueLabelNode>>,
}

// Issue labels are fetched by name only (the issues query omits label ids).
#[derive(Deserialize)]
struct IssueLabelNode {
    name: String,
}
#[derive(Deserialize)]
struct ChildrenData {
    // `issue` is null when the id doesn't resolve.
    #[serde(default)]
    issue: Option<IssueChildrenNode>,
}
#[derive(Deserialize)]
struct IssueChildrenNode {
    children: Conn<ChildNode>,
}
#[derive(Deserialize)]
struct ChildNode {
    id: String,
    identifier: String,
    title: String,
    url: String,
    #[serde(default)]
    description: Option<String>,
    // A sub-issue always has a state in practice; treated as optional so one
    // malformed node cannot fail the whole epic read.
    #[serde(default)]
    state: Option<ChildStateNode>,
    #[serde(default)]
    labels: Option<Conn<IssueLabelNode>>,
    #[serde(rename = "sortOrder", default)]
    sort_order: f64,
    #[serde(rename = "subIssueSortOrder", default)]
    sub_issue_sort_order: Option<f64>,
    #[serde(rename = "completedAt", default)]
    completed_at: Option<String>,
}
#[derive(Deserialize)]
struct ChildStateNode {
    id: String,
    name: String,
    #[serde(rename = "type", default)]
    kind: Option<String>,
}

#[derive(Deserialize)]
struct CommentsData {
    // `issue` is null when the id doesn't resolve.
    #[serde(default)]
    issue: Option<IssueCommentsNode>,
}
#[derive(Deserialize)]
struct IssueCommentsNode {
    comments: Conn<CommentNode>,
}
#[derive(Deserialize)]
struct CommentNode {
    #[serde(default)]
    id: String,
    #[serde(default)]
    parent: Option<IdNode>,
    body: String,
    #[serde(default)]
    user: Option<CommentUserNode>,
    #[serde(rename = "createdAt")]
    created_at: String,
}
#[derive(Deserialize)]
struct IdNode {
    id: String,
}
#[derive(Deserialize)]
struct CommentUserNode {
    name: String,
    // True when the comment was written by the account this client
    // authenticates as, i.e. the harness itself.
    #[serde(rename = "isMe", default)]
    is_me: bool,
}

#[derive(Deserialize)]
struct AttachmentsData {
    #[serde(default)]
    issue: Option<IssueAttachmentsNode>,
}
#[derive(Deserialize)]
struct IssueAttachmentsNode {
    attachments: Conn<AttachmentNode>,
}
#[derive(Deserialize)]
struct AttachmentNode {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    subtitle: Option<String>,
    url: String,
    #[serde(default, rename = "sourceType")]
    source_type: Option<String>,
}

// ── GraphQL documents ────────────────────────────────────────────────────────

// Linear caps GraphQL query complexity at 10,000, charged on the *requested*
// page sizes (not the rows actually returned). `teams(first: 250)` with the
// nested `states`/`labels` connections (default 50 each) costs ~32,800 and is
// rejected with HTTP 400 "Query too complex". Capping teams at 50 keeps it
// ~6,500 — comfortably under the limit, while still covering far more teams
// than any realistic workspace.
const DISCOVERY_QUERY: &str = r#"
query Discovery {
  teams(first: 50) {
    nodes {
      id name key
      states { nodes { id name type position } }
      labels { nodes { id name } }
    }
  }
}"#;

// Cheapest possible authenticated query — used as the connect-time probe that a
// freshly exchanged token works, and to record which workspace it belongs to.
const ORGANIZATION_QUERY: &str = r#"
query Organization {
  organization { id name urlKey }
}"#;

// The app's own user id in this workspace. Under an `actor=app` token `viewer`
// resolves to the app user, which is who delegated issues are assigned to.
const ME_QUERY: &str = r#"
query Me {
  viewer { id }
}"#;

// Who a *person's* token belongs to — what linking a Linear account to a
// harness account records. Under a user token `viewer` is that person.
const VIEWER_QUERY: &str = r#"
query Viewer {
  viewer { id name email }
}"#;

const AGENT_ACTIVITY_MUTATION: &str = r#"
mutation AgentActivityCreate($input: AgentActivityCreateInput!) {
  agentActivityCreate(input: $input) { success }
}"#;

// Open an agent session on an issue the harness picked up itself. Delegation
// creates one for us; a poller-claimed run has none, and without a session there
// is nowhere to stream progress — so it opens its own.
//
// `agentSessionCreateOnIssue`, NOT `agentSessionCreate`. The latter takes an
// explicit `appUserId`, which looked preferable — the session would be
// unambiguously ours rather than inferred from the calling credential — but the
// schema marks it `[Internal] Creates a new agent session on behalf of the
// current user`, and Linear answers a third-party app with `Access denied`.
// Naming an arbitrary app user is precisely the privilege it withholds.
// `agentSessionCreateOnIssue` is the public mutation and infers the app from the
// token, which is why `create_agent_session` requires an app-actor credential.
const AGENT_SESSION_CREATE_MUTATION: &str = r#"
mutation AgentSessionCreateOnIssue($input: AgentSessionCreateOnIssue!) {
  agentSessionCreateOnIssue(input: $input) { success agentSession { id } }
}"#;

// Where a single issue sits — the team that maps it to a project binding, and the
// status that binding gates on. `state` is non-null on Issue; `delegate` is null
// until an agent is delegated to it.
const ISSUE_CONTEXT_QUERY: &str = r#"
query IssueContext($id: String!) {
  issue(id: $id) {
    identifier
    title
    team { id }
    project { id }
    state { id name }
    delegate { id }
    assignee { email }
    parent { id identifier }
    labels { nodes { name } }
    cycle { id number startsAt endsAt }
  }
}"#;

// An issue's blocking relations, both ways. Kept out of `ISSUE_CONTEXT_QUERY`:
// that one runs on every webhook, and only a workflow step reading an issue
// needs to know what blocks it.
//
// Linear stores a relation once, on the issue it was made from. `relations`
// are the ones this issue holds (`blocks` there means this issue blocks the
// related one); `inverseRelations` are the ones held by others (`blocks` there
// means the other issue blocks this one).
const ISSUE_RELATIONS_QUERY: &str = r#"
query IssueRelations($id: String!) {
  issue(id: $id) {
    relations(first: 100) {
      nodes { type relatedIssue { identifier title state { name type } } }
    }
    inverseRelations(first: 100) {
      nodes { type issue { identifier title state { name type } } }
    }
  }
}"#;

// One user — who mentioned the agent or replied to it — for matching to a
// harness account by email.
const USER_QUERY: &str = r#"
query User($id: String!) {
  user(id: $id) { id name email }
}"#;

// A team's Linear projects, for binding a harness project to one. Its own
// query rather than part of discovery: nesting projects under every team there
// would take discovery past Linear's complexity cap, and only the binding form
// needs them, for one team at a time.
const TEAM_PROJECTS_QUERY: &str = r#"
query TeamProjects($id: String!) {
  team(id: $id) {
    projects(first: 100) { nodes { id name } }
  }
}"#;

// Who set a run in motion, for a run the harness fires off a Linear issue.
//
// Both facts in one round trip because both paths need a person and neither
// wants a second call: the webhook wants the assignee (Linear makes whoever
// delegates an issue its assignee, so that IS the delegator), and the poller
// wants the last human who moved the issue into the column it watches — which
// is an event, not a field, so only the history has it.
//
// `first: 25` and sorted here rather than by the API: the connection's default
// order is not documented as newest-first, and a transition older than 25
// entries is one an issue has had a long life since — falling back to the
// assignee there is better than paging through a year of edits.
//
// This is fetched once per run actually fired, never for the 50 issues a tick
// previews, so nesting a connection here does not repeat the complexity problem
// `COMMENTS_QUERY` avoids.
const ISSUE_INITIATOR_QUERY: &str = r#"
query IssueInitiator($id: String!) {
  issue(id: $id) {
    assignee { id name email }
    history(first: 25) {
      nodes {
        createdAt
        toState { id }
        actor { id name email }
      }
    }
  }
}"#;

// Issues in a team's column that are **delegated to this app**. `delegate`
// (`IssueFilter.delegate: NullableUserFilter`) is Linear's agent-delegation
// field — "the agent user that is delegated to work on this issue" — and is what
// replaced the old eligibility label as the pickup signal. Filtering server-side
// keeps the response small and makes the gate unmissable.
const ISSUES_QUERY: &str = r#"
query Preview($teamId: ID!, $stateId: ID!, $delegateId: ID!) {
  issues(first: 50, filter: {
    team: { id: { eq: $teamId } },
    state: { id: { eq: $stateId } },
    delegate: { id: { eq: $delegateId } }
  }) {
    nodes { id identifier title url description labels { nodes { name } } }
  }
}"#;
// The same, narrowed to one Linear project — for a binding that shares its
// team with others and is told apart by project. A separate document rather
// than a nullable variable: `project: { id: { eq: null } }` would ask for
// issues with *no* project, not for no filter.
const ISSUES_IN_PROJECT_QUERY: &str = r#"
query PreviewInProject($teamId: ID!, $stateId: ID!, $delegateId: ID!, $projectId: ID!) {
  issues(first: 50, filter: {
    team: { id: { eq: $teamId } },
    state: { id: { eq: $stateId } },
    delegate: { id: { eq: $delegateId } },
    project: { id: { eq: $projectId } }
  }) {
    nodes { id identifier title url description labels { nodes { name } } }
  }
}"#;
// Issues in a team's column that carry a **trigger label** and are delegated to
// nobody — what a binding with a trigger label picks up besides delegations. The filter is a
// variable (built by `label_trigger_filter`) so the optional project narrowing
// is one more key rather than another document.
const LABELLED_ISSUES_QUERY: &str = r#"
query LabelPreview($filter: IssueFilter!) {
  issues(first: 50, filter: $filter) {
    nodes { id identifier title url description labels { nodes { name } } }
  }
}"#;

/// The filter for [`LABELLED_ISSUES_QUERY`]: in the team's column, carrying
/// `label`, with no delegate. A delegated issue is already a candidate by
/// delegation, so the two sets never overlap.
pub fn label_trigger_filter(
    team_id: &str,
    state_id: &str,
    label: &str,
    project_id: Option<&str>,
) -> serde_json::Value {
    let mut filter = serde_json::json!({
        "team": { "id": { "eq": team_id } },
        "state": { "id": { "eq": state_id } },
        "delegate": { "null": true },
        "labels": { "some": { "name": { "eqIgnoreCase": label.trim() } } },
    });
    if let Some(project) = project_id {
        filter["project"] = serde_json::json!({ "id": { "eq": project } });
    }
    filter
}

// A single issue's comments connection is flat (no nested connections), so
// even first: 50 stays well under Linear's 10k complexity cap. Linear returns
// comments in createdAt order (oldest first in practice), so the reviewer's
// narrative reads top-to-bottom.
const COMMENTS_QUERY: &str = r#"
query Comments($id: String!) {
  issue(id: $id) {
    comments(first: 50) {
      nodes { id body createdAt parent { id } user { name isMe } }
    }
  }
}"#;

// Every comment on an issue, a page at a time, for `harness linear comments`.
// `COMMENTS_QUERY` stays one page: it feeds a run's task text, where a long
// thread's oldest comments matter least. A step that asks for the comments
// asked for all of them, so this one pages to the end.
const ALL_COMMENTS_QUERY: &str = r#"
query AllComments($id: String!, $after: String) {
  issue(id: $id) {
    comments(first: 100, after: $after) {
      nodes { id body createdAt parent { id } user { name isMe } }
      pageInfo { hasNextPage endCursor }
    }
  }
}"#;

// An issue's attachments ("Resources"). `first: 25`: an issue with more links
// than that is not one a run should be reading all of.
const ATTACHMENTS_QUERY: &str = r#"
query Attachments($id: String!) {
  issue(id: $id) {
    attachments(first: 25) {
      nodes { title subtitle url sourceType }
    }
  }
}"#;

// An epic's sub-issues. `first: 100` because an epic that decomposes into more
// than a hundred pieces is a planning failure, not a paging problem — and the
// orchestrator caps corrective sub-issues well below that.
const CHILDREN_QUERY: &str = r#"
query Children($id: String!) {
  issue(id: $id) {
    children(first: 100) {
      nodes {
        id identifier title url description sortOrder subIssueSortOrder completedAt
        state { id name type }
        labels { nodes { name } }
      }
    }
  }
}"#;

// ── Parsing (pure, fixture-tested) ───────────────────────────────────────────

fn gql_data<T: serde::de::DeserializeOwned>(json: &[u8]) -> Result<T, LinearError> {
    let v: serde_json::Value =
        serde_json::from_slice(json).map_err(|e| LinearError(format!("bad response: {e}")))?;
    if let Some(errs) = v
        .get("errors")
        .and_then(|e| e.as_array())
        .filter(|a| !a.is_empty())
    {
        let msg = errs
            .iter()
            .filter_map(|e| e.get("message").and_then(|m| m.as_str()))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(LinearError(format!("graphql error: {msg}")));
    }
    let data = v
        .get("data")
        .cloned()
        .ok_or_else(|| LinearError("response had no data".into()))?;
    serde_json::from_value(data).map_err(|e| LinearError(format!("bad response: {e}")))
}

/// Summarize an error response body for inclusion in a `LinearError`. Linear
/// returns a JSON `{ "errors": [{ "message": … }] }` even on HTTP 4xx (e.g. an
/// invalid API key yields a 400, not a 401), so surfacing those messages is the
/// difference between a useless "HTTP 400" and an actionable cause. Falls back
/// to a truncated raw body when it isn't the expected shape.
fn error_detail(bytes: &[u8]) -> String {
    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(bytes) {
        if let Some(msgs) = v.get("errors").and_then(|e| e.as_array()) {
            let joined = msgs
                .iter()
                .filter_map(|e| e.get("message").and_then(|m| m.as_str()))
                .collect::<Vec<_>>()
                .join("; ");
            if !joined.is_empty() {
                return joined;
            }
        }
    }
    let raw = String::from_utf8_lossy(bytes);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "(empty response body)".to_string()
    } else {
        trimmed.chars().take(300).collect()
    }
}

/// Parse a discovery response body into clean types.
pub fn parse_discovery(json: &[u8]) -> Result<Discovery, LinearError> {
    let data: DiscoveryData = gql_data(json)?;
    let teams = data
        .teams
        .nodes
        .into_iter()
        .map(|t| Team {
            id: t.id,
            name: t.name,
            key: t.key,
            states: t
                .states
                .nodes
                .into_iter()
                .map(|s| WorkflowState {
                    id: s.id,
                    name: s.name,
                    kind: s.kind,
                    position: s.position,
                })
                .collect(),
            labels: t
                .labels
                .nodes
                .into_iter()
                .map(|l| Label {
                    id: l.id,
                    name: l.name,
                })
                .collect(),
        })
        .collect();
    Ok(Discovery { teams })
}

/// Parse an organization response into a [`Workspace`].
pub fn parse_organization(json: &[u8]) -> Result<Workspace, LinearError> {
    let data: OrganizationData = gql_data(json)?;
    Ok(Workspace {
        id: data.organization.id,
        name: data.organization.name,
        url_key: data.organization.url_key,
    })
}

/// Parse an issues response. `labels` are still returned per issue — the
/// failed-label lifecycle filters on them — but there is no eligibility-label
/// gate any more: work reaches the harness by being delegated to it in Linear.
pub fn parse_issues(json: &[u8]) -> Result<Vec<Issue>, LinearError> {
    let data: IssuesData = gql_data(json)?;
    let issues = data
        .issues
        .nodes
        .into_iter()
        .map(|i| Issue {
            id: i.id,
            identifier: i.identifier,
            title: i.title,
            url: i.url,
            body: i.description,
            labels: i
                .labels
                .map(|c| c.nodes.into_iter().map(|l| l.name).collect())
                .unwrap_or_default(),
        })
        .collect();
    Ok(issues)
}
/// Parse an issue's comments response into clean types. Returns an empty vec
/// if the issue id didn't resolve (`issue: null`).
pub fn parse_comments(json: &[u8]) -> Result<Vec<Comment>, LinearError> {
    let data: CommentsData = gql_data(json)?;
    let comments = data
        .issue
        .map(|i| i.comments.nodes)
        .unwrap_or_default()
        .into_iter()
        .map(comment_of)
        .collect();
    Ok(comments)
}

fn comment_of(c: CommentNode) -> Comment {
    Comment {
        id: c.id,
        by_harness: c.user.as_ref().is_some_and(|u| u.is_me),
        author: c.user.map(|u| u.name).unwrap_or_else(|| "unknown".into()),
        created_at: c.created_at,
        parent_id: c.parent.map(|p| p.id),
        body: c.body,
    }
}

/// One page of an issue's comments, and the cursor for the next page if
/// there is one.
pub type CommentsPage = (Vec<Comment>, Option<String>);

/// One page of [`ALL_COMMENTS_QUERY`]: the comments and the cursor after them.
/// `None` when the issue doesn't resolve, which the caller reports rather than
/// printing an empty thread for a mistyped identifier.
pub fn parse_comments_page(json: &[u8]) -> Result<Option<CommentsPage>, LinearError> {
    #[derive(Deserialize)]
    struct Data {
        #[serde(default)]
        issue: Option<Issue>,
    }
    #[derive(Deserialize)]
    struct Issue {
        comments: Page,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Page {
        #[serde(default)]
        nodes: Vec<CommentNode>,
        page_info: PageInfo,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct PageInfo {
        has_next_page: bool,
        end_cursor: Option<String>,
    }
    let data: Data = gql_data(json)?;
    Ok(data.issue.map(|i| {
        let next = i
            .comments
            .page_info
            .has_next_page
            .then_some(i.comments.page_info.end_cursor)
            .flatten();
        let page = i.comments.nodes.into_iter().map(comment_of).collect();
        (page, next)
    }))
}

/// Parse an issue's `attachments` connection into [`LinkedResource`]s. An
/// attachment with no title is named by its URL.
pub fn parse_attachments(json: &[u8]) -> Result<Vec<LinkedResource>, LinearError> {
    let data: AttachmentsData = gql_data(json)?;
    Ok(data
        .issue
        .map(|i| i.attachments.nodes)
        .unwrap_or_default()
        .into_iter()
        .filter(|a| !a.url.trim().is_empty())
        .map(|a| LinkedResource {
            title: a
                .title
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| a.url.clone()),
            subtitle: a.subtitle,
            url: a.url,
            source: a.source_type,
        })
        .collect())
}

/// Parse an epic's `children` connection into build-ordered [`SubIssue`]s.
///
/// Sorted here rather than trusted from the response: Linear returns children in
/// creation order, and the orchestrator's whole model is "build them in the
/// order the plan set". That is the order of the epic's own sub-issue list
/// (`subIssueSortOrder`), which a person reads and drags on the epic. Not
/// `sortOrder`: that is the card's place on the board, which Linear gives a
/// newer issue the lower of, so pieces written 1, 2, 3 would build 3, 2, 1.
/// The board order is used only when a piece has no sub-issue order, and then
/// for every piece, since the two scales do not mix.
pub fn parse_children(json: &[u8]) -> Result<Vec<SubIssue>, LinearError> {
    let data: ChildrenData = gql_data(json)?;
    let nodes = data.issue.map(|i| i.children.nodes).unwrap_or_default();
    let by_list = nodes.iter().all(|c| c.sub_issue_sort_order.is_some());
    let mut out: Vec<SubIssue> = nodes
        .into_iter()
        .map(|c| {
            let (state_id, state, state_type) = c
                .state
                .map(|s| (s.id, s.name, s.kind.unwrap_or_default()))
                .unwrap_or_else(|| (String::new(), "unknown".into(), String::new()));
            SubIssue {
                id: c.id,
                identifier: c.identifier,
                title: c.title,
                url: c.url,
                body: c.description.filter(|d| !d.trim().is_empty()),
                state_id,
                state,
                state_type,
                labels: c
                    .labels
                    .map(|l| l.nodes.into_iter().map(|n| n.name).collect())
                    .unwrap_or_default(),
                sort_order: match c.sub_issue_sort_order {
                    Some(o) if by_list => o,
                    _ => c.sort_order,
                },
                completed_at: c.completed_at,
            }
        })
        .collect();
    // `total_cmp`, not `partial_cmp().unwrap()`: a NaN from a malformed
    // response would panic, and an epic read must not.
    out.sort_by(|a, b| a.sort_order.total_cmp(&b.sort_order));
    Ok(out)
}

// ── Agent sessions (delegation / @-mention) ──────────────────────────────────
//
// Delegating an issue to the app — or @-mentioning it — makes Linear open an
// **agent session** and deliver an `AgentSessionEvent` webhook. The session is
// the conversation surface: the harness reports progress into it as *agent
// activities* rather than as plain comments, and Linear marks a session
// unresponsive if no activity arrives within 10 seconds of `created`.

/// Which agent-session event arrived.
#[derive(Debug, Clone, PartialEq)]
pub enum AgentSessionAction {
    /// A session was opened (the issue was delegated, or the app was mentioned).
    Created,
    /// A follow-up message was posted into an existing session.
    Prompted,
    /// Any other action Linear may add; carried through so callers can ignore it
    /// without the parse failing.
    Other(String),
}

/// A parsed `AgentSessionEvent` webhook — the trigger for a delegated run.
///
/// Every field except `action` and `session_id` is optional: Linear's payload
/// varies by how the session was opened (delegation carries the issue, a mention
/// in a thread carries the comment), and being permissive here means an
/// unexpected shape degrades into a session we can still acknowledge instead of
/// a rejected webhook.
#[derive(Debug, Clone)]
pub struct AgentSessionEvent {
    pub action: AgentSessionAction,
    /// Target for [`LinearClient::create_agent_activity`].
    pub session_id: String,
    pub issue_id: Option<String>,
    pub issue_identifier: Option<String>,
    pub issue_title: Option<String>,
    pub issue_description: Option<String>,
    /// Body of the comment that opened the session, when it was a mention.
    pub comment_body: Option<String>,
    /// Who wrote the session's root comment. For a mention it is the person
    /// who mentioned the agent; for a delegation the thread is Linear's own.
    pub comment_author_id: Option<String>,
    /// The human responsible for the session — who mentioned or delegated.
    /// The email is filled only when the payload carries it.
    pub creator: Option<LinearPerson>,
    /// Opened by a mention in a reply inside a thread (`previousComments`).
    pub in_thread_mention: bool,
    /// Who wrote the message on a `prompted` event.
    pub prompt_author_id: Option<String>,
    /// Linear's pre-formatted summary of the session's context.
    pub prompt_context: Option<String>,
    /// Workspace/team-level instructions for agents.
    pub guidance: Option<String>,
    /// The new message on a `prompted` event.
    pub prompt_body: Option<String>,
}

impl AgentSessionEvent {
    /// Whether a person opened this session by @-mentioning the agent, rather
    /// than by delegating the issue to it. `None` when the payload can't tell;
    /// the caller then asks the issue whether it is delegated.
    ///
    /// Linear sends `created` for both and names no discriminator. A mention
    /// inside a thread carries `previousComments`. Otherwise the session's root
    /// comment says it: for a mention it is the comment that mentioned the
    /// agent, written by the session's creator; for a delegation it is the
    /// thread Linear opens itself ("This thread is for an agent session").
    pub fn opened_by_mention(&self) -> Option<bool> {
        if self.in_thread_mention {
            return Some(true);
        }
        let creator = self.creator.as_ref().and_then(|c| c.id.as_deref());
        match (self.comment_author_id.as_deref(), creator) {
            (Some(author), Some(creator)) => Some(author == creator),
            _ => None,
        }
    }

    /// The task text to hand a workflow: prefer the issue's own description,
    /// falling back to Linear's formatted context, then the triggering comment.
    pub fn task_text(&self) -> Option<&str> {
        [
            self.issue_description.as_deref(),
            self.prompt_context.as_deref(),
            self.comment_body.as_deref(),
        ]
        .into_iter()
        .flatten()
        .find(|s| !s.trim().is_empty())
    }
}

/// An activity the agent emits into a session. `Response` is what tells Linear
/// the work is finished — sessions complete on it, so it is sent exactly once.
#[derive(Debug, Clone)]
pub enum AgentActivity {
    /// Internal reasoning. The `created` acknowledgement must be one of these.
    Thought { body: String },
    /// A step being taken. `result` is filled in when it's known.
    Action {
        action: String,
        parameter: String,
        result: Option<String>,
    },
    /// Terminal success — completes the session.
    Response { body: String },
    /// Terminal failure.
    Error { body: String },
}

impl AgentActivity {
    /// The `content` object of an `agentActivityCreate` input.
    fn content(&self) -> serde_json::Value {
        match self {
            Self::Thought { body } => serde_json::json!({ "type": "thought", "body": body }),
            Self::Action {
                action,
                parameter,
                result,
            } => {
                let mut v = serde_json::json!({
                    "type": "action", "action": action, "parameter": parameter,
                });
                if let Some(r) = result {
                    v["result"] = serde_json::Value::String(r.clone());
                }
                v
            }
            Self::Response { body } => serde_json::json!({ "type": "response", "body": body }),
            Self::Error { body } => serde_json::json!({ "type": "error", "body": body }),
        }
    }
}

// Wire types for the webhook payload. All nested pieces are optional — see
// `AgentSessionEvent`.
#[derive(Deserialize)]
struct AgentSessionEventWire {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    #[serde(rename = "agentSession")]
    agent_session: Option<AgentSessionWire>,
    #[serde(default)]
    #[serde(rename = "agentActivity")]
    agent_activity: Option<AgentActivityWire>,
    #[serde(default)]
    #[serde(rename = "promptContext")]
    prompt_context: Option<String>,
    #[serde(default)]
    guidance: Option<String>,
    /// Present only when the session was opened by mentioning the agent in a
    /// reply inside a thread.
    #[serde(default)]
    #[serde(rename = "previousComments")]
    previous_comments: Option<Vec<serde_json::Value>>,
}

#[derive(Deserialize)]
struct AgentSessionWire {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    issue: Option<SessionIssueWire>,
    #[serde(default)]
    comment: Option<SessionCommentWire>,
    /// The human responsible for the session.
    #[serde(default)]
    #[serde(rename = "creatorId")]
    creator_id: Option<String>,
    #[serde(default)]
    creator: Option<UserWire>,
    // Linear also supplies these at session level on some payloads.
    #[serde(default)]
    #[serde(rename = "promptContext")]
    prompt_context: Option<String>,
    #[serde(default)]
    guidance: Option<String>,
}

#[derive(Deserialize)]
struct SessionIssueWire {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    identifier: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Deserialize)]
struct SessionCommentWire {
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    #[serde(rename = "userId")]
    user_id: Option<String>,
}

#[derive(Deserialize)]
struct UserWire {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    email: Option<String>,
}

#[derive(Deserialize)]
struct AgentActivityWire {
    #[serde(default)]
    body: Option<String>,
    /// Where Linear's schema puts a prompt's text; `body` is what earlier
    /// payloads carried at the top level.
    #[serde(default)]
    content: Option<ActivityContentWire>,
    /// Who wrote it.
    #[serde(default)]
    #[serde(rename = "userId")]
    user_id: Option<String>,
}

#[derive(Deserialize)]
struct ActivityContentWire {
    #[serde(default)]
    body: Option<String>,
}

/// Parse an agent-session webhook body.
///
/// `Ok(None)` means "not an agent-session event" — Linear delivers other event
/// types to the same endpoint, and those are acknowledged and ignored rather
/// than treated as errors.
pub fn parse_agent_session_event(json: &[u8]) -> Result<Option<AgentSessionEvent>, LinearError> {
    let wire: AgentSessionEventWire =
        serde_json::from_slice(json).map_err(|e| LinearError(format!("bad webhook: {e}")))?;
    if wire.kind != "AgentSessionEvent" {
        return Ok(None);
    }
    let action = match wire.action.as_deref() {
        Some("created") => AgentSessionAction::Created,
        Some("prompted") => AgentSessionAction::Prompted,
        Some(other) => AgentSessionAction::Other(other.to_string()),
        None => return Err(LinearError("agent session event had no action".into())),
    };
    let session = wire.agent_session;
    let session_id = session
        .as_ref()
        .and_then(|s| s.id.clone())
        .ok_or_else(|| LinearError("agent session event had no agentSession.id".into()))?;
    let issue = session.as_ref().and_then(|s| s.issue.as_ref());
    let creator = session.as_ref().and_then(|s| s.creator.as_ref());
    let creator_id = session
        .as_ref()
        .and_then(|s| s.creator_id.clone())
        .or_else(|| creator.and_then(|c| c.id.clone()));
    let comment = session.as_ref().and_then(|s| s.comment.as_ref());
    let activity = wire.agent_activity;
    Ok(Some(AgentSessionEvent {
        action,
        session_id,
        issue_id: issue.and_then(|i| i.id.clone()),
        issue_identifier: issue.and_then(|i| i.identifier.clone()),
        issue_title: issue.and_then(|i| i.title.clone()),
        issue_description: issue.and_then(|i| i.description.clone()),
        comment_body: comment.and_then(|c| c.body.clone()),
        comment_author_id: comment.and_then(|c| c.user_id.clone()),
        creator: creator_id.map(|id| LinearPerson {
            id: Some(id),
            name: creator.and_then(|c| c.name.clone()),
            email: creator.and_then(|c| c.email.clone()),
        }),
        in_thread_mention: wire.previous_comments.is_some(),
        // Top-level wins; Linear has carried this at either level.
        prompt_context: wire
            .prompt_context
            .or_else(|| session.as_ref().and_then(|s| s.prompt_context.clone())),
        guidance: wire
            .guidance
            .or_else(|| session.as_ref().and_then(|s| s.guidance.clone())),
        prompt_author_id: activity.as_ref().and_then(|a| a.user_id.clone()),
        prompt_body: activity.and_then(|a| a.body.or_else(|| a.content.and_then(|c| c.body))),
    }))
}

/// A person Linear knows about, as thin as attribution needs.
///
/// `email` is the join key to a harness account; `name` is what a human reads
/// when there is no account to join to. Both optional because Linear will not
/// always disclose an email (a guest, a restricted workspace), and a name with
/// no email is still worth showing.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LinearPerson {
    pub id: Option<String>,
    pub name: Option<String>,
    pub email: Option<String>,
}

impl LinearPerson {
    /// Whether this is anyone at all — a row where Linear disclosed nothing is
    /// indistinguishable from no row.
    fn is_someone(&self) -> bool {
        self.name.is_some() || self.email.is_some() || self.id.is_some()
    }
}

/// Who to credit for a run fired off an issue.
///
/// Two candidates rather than one answer, because the caller knows which
/// question it is asking: the poller wants `moved_into_state` (an event — who
/// pushed this into the column being watched) and falls back to `assignee`;
/// the webhook wants `assignee` outright, since delegation is itself the
/// trigger and Linear assigns the delegator.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct IssueInitiator {
    /// The issue's assignee. For a delegated issue this is the delegator.
    pub assignee: Option<LinearPerson>,
    /// The last human to move the issue into the requested state, if one was
    /// requested and a transition was found.
    pub moved_into_state: Option<LinearPerson>,
}

impl IssueInitiator {
    /// The person to credit, preferring the state move over the assignee.
    ///
    /// The order is the whole point: an issue delegated by one person and later
    /// dragged into a re-run column by another is a second run driven by the
    /// second person, and crediting the original delegator would attribute a
    /// reviewer's request to whoever happened to file the ticket.
    pub fn best(&self) -> Option<&LinearPerson> {
        self.moved_into_state.as_ref().or(self.assignee.as_ref())
    }
}

/// Where an issue sits: the team it belongs to, the status it is in, and the
/// agent (if any) it is delegated to. Every field is optional so an unresolvable
/// id degrades instead of erroring.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct IssueContext {
    /// Human identifier, e.g. `AIH-12`. Names the epic's integration branch.
    pub identifier: Option<String>,
    /// The issue's title, which becomes the epic's pull request title.
    pub title: Option<String>,
    pub team_id: Option<String>,
    /// The Linear project the issue belongs to, if any — what a binding
    /// narrowed to one project matches on.
    pub project_id: Option<String>,
    pub state_id: Option<String>,
    /// Human-readable status name, for messages ("… is in Backlog").
    pub state_name: Option<String>,
    /// The agent user delegated to this issue, if any.
    pub delegate_id: Option<String>,
    /// The email of the person the issue is assigned to, if anyone.
    pub assignee: Option<String>,
    /// The epic this is a piece of, if it is one.
    ///
    /// The supervisor fires on a *sub-issue* and has to reach its epic — to
    /// count what else is under it, and to file a corrective beside it. Nothing
    /// else in the client goes upward.
    pub parent_id: Option<String>,
    /// The epic's human identifier, which is what its branch is named
    /// after. Carried beside `parent_id` so naming a branch costs no
    /// second read.
    pub parent_identifier: Option<String>,
    /// Label names on the issue. `corrective` is how a fix round is counted,
    /// since the count lives in Linear rather than in a table here.
    pub labels: Vec<String>,
    /// The cycle the issue is in, `None` when it is in none.
    pub cycle: Option<Cycle>,
}

/// What blocks an issue and what it blocks. Related and duplicate links are
/// left out: neither stops work.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct IssueRelations {
    pub blocked_by: Vec<RelatedIssue>,
    pub blocks: Vec<RelatedIssue>,
}

/// The other end of a relation, with enough of its state to tell an open
/// blocker from a finished one without a second read.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RelatedIssue {
    pub identifier: String,
    pub title: Option<String>,
    pub state_name: Option<String>,
    /// Linear's state type: `triage`, `backlog`, `unstarted`, `started`,
    /// `completed` or `canceled`.
    pub state_type: Option<String>,
}

/// Parse an issue's blocking relations. An unresolvable issue id yields no
/// relations rather than an error, as [`parse_issue_context`] does.
pub fn parse_issue_relations(json: &[u8]) -> Result<IssueRelations, LinearError> {
    #[derive(Deserialize)]
    struct Data {
        #[serde(default)]
        issue: Option<IssueNode>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct IssueNode {
        #[serde(default)]
        relations: Option<Conn<RelationNode>>,
        #[serde(default)]
        inverse_relations: Option<Conn<RelationNode>>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct RelationNode {
        #[serde(rename = "type")]
        kind: String,
        // `relatedIssue` on a held relation, `issue` on an inverse one: the
        // query asks for whichever is the other end.
        #[serde(default)]
        related_issue: Option<OtherIssue>,
        #[serde(default)]
        issue: Option<OtherIssue>,
    }
    #[derive(Deserialize)]
    struct OtherIssue {
        identifier: String,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        state: Option<StateWire>,
    }
    #[derive(Deserialize)]
    struct StateWire {
        #[serde(default)]
        name: Option<String>,
        #[serde(default, rename = "type")]
        kind: Option<String>,
    }
    fn blocking(conn: Option<Conn<RelationNode>>) -> Vec<RelatedIssue> {
        conn.map(|c| c.nodes)
            .unwrap_or_default()
            .into_iter()
            .filter(|n| n.kind == "blocks")
            .filter_map(|n| n.related_issue.or(n.issue))
            .map(|o| {
                let (state_name, state_type) = o.state.map_or((None, None), |s| (s.name, s.kind));
                RelatedIssue {
                    identifier: o.identifier,
                    title: o.title,
                    state_name,
                    state_type,
                }
            })
            .collect()
    }

    let data: Data = gql_data(json)?;
    let Some(issue) = data.issue else {
        return Ok(IssueRelations::default());
    };
    Ok(IssueRelations {
        blocked_by: blocking(issue.inverse_relations),
        blocks: blocking(issue.relations),
    })
}

/// A team's cycle, as an issue sits in one or a step names one.
///
/// Printed as `{ number, starts_at, ends_at }`: the number is what people say
/// ("cycle 42"), and the id is only for writing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Cycle {
    #[serde(skip)]
    pub id: String,
    pub number: u32,
    pub starts_at: Option<String>,
    pub ends_at: Option<String>,
}

/// A cycle as Linear sends it. `number` is a `Float` in Linear's schema,
/// although it is only ever a whole number.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CycleWire {
    id: String,
    number: f64,
    #[serde(default)]
    starts_at: Option<String>,
    #[serde(default)]
    ends_at: Option<String>,
}

impl From<CycleWire> for Cycle {
    fn from(w: CycleWire) -> Self {
        Self {
            id: w.id,
            number: w.number.max(0.0) as u32,
            starts_at: w.starts_at,
            ends_at: w.ends_at,
        }
    }
}

/// Which of a team's cycles a step means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CycleRef {
    /// The cycle running now.
    Current,
    /// The team's upcoming cycle.
    Next,
    /// The cycle with this number.
    Number(u32),
}

impl CycleRef {
    /// `current`, `next` or a cycle number. `none` is not a cycle, so it is
    /// the caller's to handle.
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        if s.eq_ignore_ascii_case("current") {
            Some(Self::Current)
        } else if s.eq_ignore_ascii_case("next") {
            Some(Self::Next)
        } else {
            s.parse().ok().map(Self::Number)
        }
    }

    /// This cycle as a Linear `CycleFilter`, without the team.
    fn filter(self) -> serde_json::Value {
        match self {
            Self::Current => serde_json::json!({ "isActive": { "eq": true } }),
            Self::Next => serde_json::json!({ "isNext": { "eq": true } }),
            Self::Number(n) => serde_json::json!({ "number": { "eq": n } }),
        }
    }
}

impl std::fmt::Display for CycleRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Current => f.write_str("current"),
            Self::Next => f.write_str("next"),
            Self::Number(n) => write!(f, "{n}"),
        }
    }
}

/// Which issues a listing keeps, by cycle.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CycleFilter {
    /// In a cycle or not.
    #[default]
    Any,
    /// Only issues in no cycle.
    None,
    /// Only issues in this cycle.
    In(CycleRef),
}

/// Parse who set an issue in motion.
///
/// `into_state` is the state whose most recent arrival we want (the column the
/// poller watches); pass `None` to ask only for the assignee. `app_user_id` is
/// this harness's own Linear identity, and excluding it is not a nicety: the
/// harness moves issues itself — to in-progress on pickup, onward at completion
/// — so its own transitions sit in the same history, and the most recent
/// arrival into a column is quite often the harness putting it back. Crediting
/// a run to the harness would make the whole field useless precisely on the
/// issues it works hardest.
///
/// Entries with no `actor` are skipped for the same reason by a different
/// route: Linear reports an OAuth app's actions under `botActor`, leaving
/// `actor` null, so a null actor is a machine — never the human we are after.
pub fn parse_issue_initiator(
    json: &[u8],
    into_state: Option<&str>,
    app_user_id: Option<&str>,
) -> Result<IssueInitiator, LinearError> {
    #[derive(Deserialize)]
    struct Data {
        #[serde(default)]
        issue: Option<IssueWire>,
    }
    #[derive(Deserialize)]
    struct IssueWire {
        #[serde(default)]
        assignee: Option<PersonWire>,
        #[serde(default)]
        history: Option<HistoryWire>,
    }
    #[derive(Deserialize)]
    struct HistoryWire {
        #[serde(default)]
        nodes: Vec<HistoryNodeWire>,
    }
    #[derive(Deserialize)]
    struct HistoryNodeWire {
        #[serde(rename = "createdAt")]
        #[serde(default)]
        created_at: Option<String>,
        #[serde(rename = "toState")]
        #[serde(default)]
        to_state: Option<StateWire>,
        #[serde(default)]
        actor: Option<PersonWire>,
    }
    #[derive(Deserialize)]
    struct StateWire {
        #[serde(default)]
        id: Option<String>,
    }
    #[derive(Deserialize)]
    struct PersonWire {
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        email: Option<String>,
    }
    impl From<PersonWire> for LinearPerson {
        fn from(p: PersonWire) -> Self {
            LinearPerson {
                id: p.id,
                name: p.name,
                email: p.email,
            }
        }
    }

    let data: Data = gql_data(json)?;
    let Some(issue) = data.issue else {
        return Ok(IssueInitiator::default());
    };

    let assignee = issue
        .assignee
        .map(LinearPerson::from)
        .filter(LinearPerson::is_someone);

    let moved_into_state = into_state.and_then(|want| {
        let mut arrivals: Vec<HistoryNodeWire> = issue
            .history
            .map(|h| h.nodes)
            .unwrap_or_default()
            .into_iter()
            .filter(|n| n.to_state.as_ref().and_then(|s| s.id.as_deref()) == Some(want))
            .filter(|n| {
                n.actor
                    .as_ref()
                    .is_some_and(|a| a.id.as_deref().is_none_or(|id| Some(id) != app_user_id))
            })
            .collect();
        // Sorted here rather than trusted from the API. Missing timestamps sort
        // last so a well-formed entry always wins over one we cannot place.
        arrivals.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        arrivals
            .into_iter()
            .next()
            .and_then(|n| n.actor)
            .map(LinearPerson::from)
            .filter(LinearPerson::is_someone)
    });

    Ok(IssueInitiator {
        assignee,
        moved_into_state,
    })
}

/// Parse an issue's team / status / delegate. An unresolvable issue id yields a
/// default (all-`None`) context rather than an error.
pub fn parse_issue_context(json: &[u8]) -> Result<IssueContext, LinearError> {
    #[derive(Deserialize)]
    struct Data {
        #[serde(default)]
        issue: Option<IssueNode>,
    }
    #[derive(Deserialize)]
    struct IssueNode {
        #[serde(default)]
        identifier: Option<String>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        team: Option<IdRef>,
        #[serde(default)]
        project: Option<IdRef>,
        #[serde(default)]
        state: Option<StateRef>,
        #[serde(default)]
        delegate: Option<IdRef>,
        #[serde(default)]
        assignee: Option<EmailRef>,
        #[serde(default)]
        parent: Option<NamedRef>,
        #[serde(default)]
        labels: Option<Conn<IssueLabelNode>>,
        #[serde(default)]
        cycle: Option<CycleWire>,
    }
    #[derive(Deserialize)]
    struct IdRef {
        id: String,
    }
    #[derive(Deserialize)]
    struct NamedRef {
        id: String,
        #[serde(default)]
        identifier: Option<String>,
    }
    #[derive(Deserialize)]
    struct EmailRef {
        #[serde(default)]
        email: Option<String>,
    }
    #[derive(Deserialize)]
    struct StateRef {
        id: String,
        #[serde(default)]
        name: Option<String>,
    }
    let data: Data = gql_data(json)?;
    let Some(issue) = data.issue else {
        return Ok(IssueContext::default());
    };
    let parent = issue.parent;
    Ok(IssueContext {
        identifier: issue.identifier,
        title: issue.title,
        team_id: issue.team.map(|t| t.id),
        project_id: issue.project.map(|p| p.id),
        state_id: issue.state.as_ref().map(|s| s.id.clone()),
        state_name: issue.state.and_then(|s| s.name),
        delegate_id: issue.delegate.map(|d| d.id),
        assignee: issue.assignee.and_then(|a| a.email),
        parent_identifier: parent.as_ref().and_then(|p| p.identifier.clone()),
        parent_id: parent.map(|p| p.id),
        labels: issue
            .labels
            .map(|l| l.nodes.into_iter().map(|n| n.name).collect())
            .unwrap_or_default(),
        cycle: issue.cycle.map(Cycle::from),
    })
}

/// Parse a `user(id:)` response. An unknown user is an error: the caller is
/// deciding whether someone may use the harness, and "nobody" can't.
pub fn parse_user(json: &[u8]) -> Result<LinearPerson, LinearError> {
    #[derive(Deserialize)]
    struct Data {
        #[serde(default)]
        user: Option<UserWire>,
    }
    let data: Data = gql_data(json)?;
    let user = data
        .user
        .ok_or_else(|| LinearError("Linear has no such user".into()))?;
    Ok(LinearPerson {
        id: user.id,
        name: user.name,
        email: user.email,
    })
}

/// Parse `query Viewer { viewer { id name email } }`. Linear always has a
/// viewer for a valid token, so one without an id is an error: the caller is
/// about to record it as somebody's identity.
pub fn parse_viewer(json: &[u8]) -> Result<LinearPerson, LinearError> {
    #[derive(Deserialize)]
    struct Data {
        viewer: UserWire,
    }
    let data: Data = gql_data(json)?;
    let viewer = data.viewer;
    if viewer.id.as_deref().is_none_or(str::is_empty) {
        return Err(LinearError(
            "Linear did not say who this token belongs to".into(),
        ));
    }
    Ok(LinearPerson {
        id: viewer.id,
        name: viewer.name,
        email: viewer.email,
    })
}

/// Parse a team's projects. An unknown team reads as none.
pub fn parse_team_projects(json: &[u8]) -> Result<Vec<LinearProject>, LinearError> {
    #[derive(Deserialize)]
    struct Data {
        #[serde(default)]
        team: Option<TeamNode>,
    }
    #[derive(Deserialize)]
    struct TeamNode {
        projects: Conn<ProjectNode>,
    }
    #[derive(Deserialize)]
    struct ProjectNode {
        id: String,
        name: String,
    }
    let data: Data = gql_data(json)?;
    let mut projects: Vec<LinearProject> = data
        .team
        .map(|t| {
            t.projects
                .nodes
                .into_iter()
                .map(|p| LinearProject {
                    id: p.id,
                    name: p.name,
                })
                .collect()
        })
        .unwrap_or_default();
    projects.sort_by_key(|p| p.name.to_lowercase());
    Ok(projects)
}

/// Parse `query Me { viewer { id } }` — the app's user id in this workspace.
pub fn parse_app_user_id(json: &[u8]) -> Result<String, LinearError> {
    #[derive(Deserialize)]
    struct Data {
        viewer: Viewer,
    }
    #[derive(Deserialize)]
    struct Viewer {
        id: String,
    }
    let data: Data = gql_data(json)?;
    Ok(data.viewer.id)
}

// ── Uploaded files (images pasted into issues and comments) ──────────────────

/// Host serving Linear's uploaded files. **The only host we ever fetch from.**
///
/// Issue and comment text is written by anyone who can file an issue, so treating
/// the URLs in it as fetchable would be an SSRF hole. Everything else found in the
/// markdown is left alone.
const UPLOADS_HOST: &str = "https://uploads.linear.app/";

/// A downloaded upload.
#[derive(Debug, Clone)]
pub struct Upload {
    pub bytes: Vec<u8>,
    /// The `Content-Type` Linear served it as.
    pub content_type: String,
}

impl Upload {
    /// File extension for the served content type, or `None` for a type we don't
    /// hand to models. Deliberately no SVG: it can carry script, and no model
    /// needs it.
    pub fn extension(&self) -> Option<&'static str> {
        match self.content_type.split(';').next()?.trim() {
            "image/png" => Some("png"),
            "image/jpeg" => Some("jpg"),
            "image/gif" => Some("gif"),
            "image/webp" => Some("webp"),
            _ => None,
        }
    }
}

/// Every `uploads.linear.app` URL in some markdown, in order of appearance and
/// deduplicated.
///
/// Matches bare occurrences rather than only markdown image syntax, so a link
/// (`[file](…)`) or a plain pasted URL is picked up too. Trailing markdown or
/// sentence punctuation is trimmed — Linear's upload paths are UUID segments, so
/// nothing legitimate ends in `)`, `"` or `.`.
pub fn extract_upload_urls(markdown: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (idx, _) in markdown.match_indices(UPLOADS_HOST) {
        let tail = &markdown[idx..];
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | '"' | '\'' | '>' | '<' | '|'))
            .unwrap_or(tail.len());
        let url = tail[..end].trim_end_matches(['.', ',', ';', ':', '!', '?']);
        // A bare host with no path is not a file.
        if url.len() > UPLOADS_HOST.len() && !out.iter().any(|u| u == url) {
            out.push(url.to_string());
        }
    }
    out
}

// ── HTTP client ──────────────────────────────────────────────────────────────

/// How a [`LinearClient`] authenticates — and therefore **who Linear records as
/// the author** of everything the harness writes.
#[derive(Debug, Clone)]
pub enum LinearAuth {
    /// An OAuth access token from an `actor=app` install. Sent as `Bearer …`;
    /// comments, status moves and attachments are attributed to the *application*.
    /// This is the intended mode.
    OauthToken(String),
    /// A personal API key, sent in `Authorization` **verbatim** (not `Bearer`).
    /// Legacy: Linear resolves the key to the person who minted it, so the
    /// harness's comments read as written by that human.
    PersonalKey(String),
}

impl LinearAuth {
    /// The `Authorization` header value for this scheme.
    fn header_value(&self) -> String {
        match self {
            // Linear's OAuth tokens are ordinary bearer tokens.
            Self::OauthToken(t) => format!("Bearer {t}"),
            Self::PersonalKey(k) => k.clone(),
        }
    }

    /// Whether writes made with this credential are attributed to the app
    /// rather than a human — what the UI reports as the connection mode.
    pub fn is_app_actor(&self) -> bool {
        matches!(self, Self::OauthToken(_))
    }
}

/// How long one workspace's discovery result is reused.
///
/// Discovery is the most expensive query the harness sends: 50 teams, each
/// with up to 50 statuses and 50 labels, costs several thousand of Linear's
/// complexity points, against a budget of 2,000,000 an hour per workspace.
/// Every client is built per request, and many paths ask for it (the project
/// page, its wiring check, the Triggers page once per project, the poller's
/// label lookups, MCP, a run's `harness linear` calls), so without sharing a
/// result a few open tabs exhaust the budget. Teams, statuses and labels change
/// rarely; a minute's delay before a new one appears is the trade.
const DISCOVERY_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// Process-wide discovery results, keyed by credential.
///
/// Keyed by a hash of the `Authorization` value rather than the value itself,
/// so this map doesn't hold a second long-lived copy of every token. Two
/// connections to one workspace each get their own entry, which costs a query
/// but never serves one credential's view to another.
struct DiscoveryCache {
    entries: std::sync::Mutex<std::collections::HashMap<u64, (std::time::Instant, Discovery)>>,
}

impl DiscoveryCache {
    fn new() -> Self {
        Self {
            entries: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    fn global() -> &'static Self {
        static CACHE: std::sync::OnceLock<DiscoveryCache> = std::sync::OnceLock::new();
        CACHE.get_or_init(Self::new)
    }

    fn key(auth: &LinearAuth) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        auth.header_value().hash(&mut h);
        h.finish()
    }

    fn get(&self, key: u64, now: std::time::Instant) -> Option<Discovery> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .get(&key)
            .filter(|(at, _)| now.saturating_duration_since(*at) < DISCOVERY_TTL)
            .map(|(_, d)| d.clone())
    }

    fn put(&self, key: u64, now: std::time::Instant, discovery: Discovery) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        // Drop expired entries while here, so a rotated token's slot doesn't
        // linger for the life of the process.
        entries.retain(|_, (at, _)| now.saturating_duration_since(*at) < DISCOVERY_TTL);
        entries.insert(key, (now, discovery));
    }
}

/// How long a single Linear API call may take before it is abandoned.
///
/// reqwest applies **no** timeout by default, so a connection that opens and then
/// stalls waits forever. That is not merely slow: the poller awaits these calls
/// inline in its tick loop, so one hung request stops every claim from being
/// swept — no progress activities, no status transitions — for the lifetime of the
/// process, with nothing logged. Generous enough for a slow GraphQL query, finite
/// so a wedged socket cannot outlive it.
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
// A zero or absent timeout is the bug this constant exists to prevent, so it is
// checked at compile time rather than trusted to review.
const _: () = assert!(REQUEST_TIMEOUT.as_secs() > 0 && REQUEST_TIMEOUT.as_secs() <= 120);

/// A Linear GraphQL client.
pub struct LinearClient {
    http: reqwest::Client,
    auth: LinearAuth,
    /// Linear's GraphQL endpoint; another only in tests (see
    /// [`Self::with_endpoint`]).
    endpoint: String,
}

impl LinearClient {
    /// Build a client from a **personal API key** (legacy attribution — see
    /// [`LinearAuth::PersonalKey`]). Prefer [`Self::with_auth`] with an
    /// [`LinearAuth::OauthToken`].
    pub fn new(api_key: impl Into<String>) -> Self {
        Self::with_auth(LinearAuth::PersonalKey(api_key.into()))
    }

    /// Build a client for an explicit auth scheme.
    pub fn with_auth(auth: LinearAuth) -> Self {
        Self {
            // Falls back to an untimed client only if the builder fails, which it
            // does not for a timeout-only config.
            http: reqwest::Client::builder()
                .timeout(REQUEST_TIMEOUT)
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
            auth,
            endpoint: LINEAR_GRAPHQL_URL.to_string(),
        }
    }

    /// Send GraphQL to `url` instead of Linear: a stand-in, for tests that
    /// need a whole operation (lookups and the write) rather than one parse.
    pub fn with_endpoint(mut self, url: impl Into<String>) -> Self {
        self.endpoint = url.into();
        self
    }

    async fn post(&self, body: serde_json::Value) -> Result<Vec<u8>, LinearError> {
        let resp = self
            .http
            .post(&self.endpoint)
            .header(reqwest::header::AUTHORIZATION, self.auth.header_value())
            .json(&body)
            .send()
            .await
            .map_err(|e| LinearError(format!("request failed: {e}")))?;
        let status = resp.status();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| LinearError(format!("read body failed: {e}")))?;
        if !status.is_success() {
            return Err(LinearError(format!(
                "HTTP {} from Linear: {}",
                status.as_u16(),
                error_detail(&bytes)
            )));
        }
        Ok(bytes.to_vec())
    }

    /// Download an uploaded file (an image pasted into an issue or comment).
    ///
    /// Linear's file storage takes the same credential as the GraphQL API — an
    /// unauthenticated request is refused with 401 — so this reuses the client's
    /// auth header. `max_bytes` guards against a pathological file; note it is
    /// *not* a model-facing size limit, since the agent's own tooling downscales
    /// (a plain screenshot is a few hundred KB, a photo can be tens of MB).
    ///
    /// Refuses any URL outside [`UPLOADS_HOST`]: the markdown it came from is
    /// user-authored, so fetching arbitrary hosts would be an SSRF hole.
    pub async fn download_upload(
        &self,
        url: &str,
        max_bytes: usize,
    ) -> Result<Upload, LinearError> {
        if !url.starts_with(UPLOADS_HOST) {
            return Err(LinearError(format!(
                "refusing to download `{url}`: not a {UPLOADS_HOST} URL"
            )));
        }
        let resp = self
            .http
            .get(url)
            .header(reqwest::header::AUTHORIZATION, self.auth.header_value())
            .send()
            .await
            .map_err(|e| LinearError(format!("upload request failed: {e}")))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(LinearError(format!(
                "HTTP {} downloading upload",
                status.as_u16()
            )));
        }
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        // Reject on the advertised length before reading, when it's given.
        if let Some(len) = resp.content_length() {
            if len as usize > max_bytes {
                return Err(LinearError(format!(
                    "upload is {len} bytes, over the {max_bytes} limit"
                )));
            }
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| LinearError(format!("read upload failed: {e}")))?;
        // …and again on what actually arrived, since the header is a claim.
        if bytes.len() > max_bytes {
            return Err(LinearError(format!(
                "upload is {} bytes, over the {max_bytes} limit",
                bytes.len()
            )));
        }
        Ok(Upload {
            bytes: bytes.to_vec(),
            content_type,
        })
    }

    /// The workspace this credential belongs to — also the cheapest probe that
    /// the credential authenticates at all.
    pub async fn organization(&self) -> Result<Workspace, LinearError> {
        let body = serde_json::json!({ "query": ORGANIZATION_QUERY });
        parse_organization(&self.post(body).await?)
    }

    /// The app's own user id in this workspace (`viewer` under an app-actor
    /// token). Recorded at connect time so delegated issues can be recognised.
    pub async fn app_user_id(&self) -> Result<String, LinearError> {
        let body = serde_json::json!({ "query": ME_QUERY });
        parse_app_user_id(&self.post(body).await?)
    }

    /// Who this token belongs to. Meaningful for a person's token — under the
    /// app-actor token it is the app, which is what [`Self::app_user_id`] reads.
    pub async fn viewer(&self) -> Result<LinearPerson, LinearError> {
        let body = serde_json::json!({ "query": VIEWER_QUERY });
        parse_viewer(&self.post(body).await?)
    }

    /// Where an issue sits — team, status and delegated agent.
    pub async fn issue_context(&self, issue_id: &str) -> Result<IssueContext, LinearError> {
        let body = serde_json::json!({
            "query": ISSUE_CONTEXT_QUERY,
            "variables": { "id": issue_id },
        });
        parse_issue_context(&self.post(body).await?)
    }

    /// What blocks an issue and what it blocks.
    pub async fn issue_relations(&self, issue_id: &str) -> Result<IssueRelations, LinearError> {
        let body = serde_json::json!({
            "query": ISSUE_RELATIONS_QUERY,
            "variables": { "id": issue_id },
        });
        parse_issue_relations(&self.post(body).await?)
    }

    /// Who set this issue in motion: its assignee, and — when `into_state` is
    /// given — the last human to move it into that state.
    ///
    /// `app_user_id` is this harness's own Linear identity, excluded from the
    /// history so the harness's own status moves are never mistaken for a
    /// person asking for something. Called once per run fired, not per issue
    /// previewed.
    pub async fn issue_initiator(
        &self,
        issue_id: &str,
        into_state: Option<&str>,
        app_user_id: Option<&str>,
    ) -> Result<IssueInitiator, LinearError> {
        let body = serde_json::json!({
            "query": ISSUE_INITIATOR_QUERY,
            "variables": { "id": issue_id },
        });
        parse_issue_initiator(&self.post(body).await?, into_state, app_user_id)
    }

    /// One Linear user, by id: who mentioned the agent, or who replied to it.
    /// The email is the join key to a harness account.
    pub async fn user(&self, user_id: &str) -> Result<LinearPerson, LinearError> {
        let body = serde_json::json!({
            "query": USER_QUERY,
            "variables": { "id": user_id },
        });
        parse_user(&self.post(body).await?)
    }

    /// Emit an activity into an agent session.
    ///
    /// Time-critical for the first one: Linear marks a session unresponsive if
    /// nothing arrives within 10 seconds of the `created` webhook, so the
    /// acknowledging [`AgentActivity::Thought`] is sent before any slower work.
    /// Open an agent session on `issue_id` for our own app user, returning its id.
    ///
    /// Delegation creates a session for us; a run the **poller** claimed has none,
    /// so it opens one and streams progress into it rather than posting detached
    /// comments. A fresh session per claim is deliberate: a re-claim after a
    /// failure is a new attempt, and reusing the previous session would mean
    /// posting into one that has already terminated (`complete`/`error`), which
    /// Linear does not document as accepted.
    /// Requires an app-actor (OAuth) credential: the mutation attributes the
    /// session to whoever is calling, so a personal API key would either be
    /// refused or open a session belonging to that human. Refusing up front beats
    /// a round-trip that fails, and the caller falls back to plain comments.
    pub async fn create_agent_session(&self, issue_id: &str) -> Result<String, LinearError> {
        session_auth_check(&self.auth)?;
        let body = serde_json::json!({
            "query": AGENT_SESSION_CREATE_MUTATION,
            "variables": { "input": { "issueId": issue_id } },
        });
        parse_created_session(&self.post(body).await?)
    }

    pub async fn create_agent_activity(
        &self,
        session_id: &str,
        activity: &AgentActivity,
    ) -> Result<(), LinearError> {
        let body = serde_json::json!({
            "query": AGENT_ACTIVITY_MUTATION,
            "variables": { "input": {
                "agentSessionId": session_id,
                "content": activity.content(),
            }},
        });
        expect_mutation_success(&self.post(body).await?, "agentActivityCreate")
    }

    /// List the workspace's teams + states + labels.
    ///
    /// Served from [`DiscoveryCache`] for [`DISCOVERY_TTL`] after a successful
    /// fetch. Errors are not cached, so a failure is retried on the next call.
    pub async fn discover(&self) -> Result<Discovery, LinearError> {
        let key = DiscoveryCache::key(&self.auth);
        if let Some(hit) = DiscoveryCache::global().get(key, std::time::Instant::now()) {
            return Ok(hit);
        }
        let body = serde_json::json!({ "query": DISCOVERY_QUERY });
        let fresh = parse_discovery(&self.post(body).await?)?;
        DiscoveryCache::global().put(key, std::time::Instant::now(), fresh.clone());
        Ok(fresh)
    }

    /// Issues in `team + state` that are **delegated to `delegate_id`** (the
    /// harness's own app user). Read-only — does not claim or modify anything.
    ///
    /// Both gates are deliberate: delegation says a human wants the harness on
    /// it, the status says the work is ready to start.
    pub async fn preview_issues(
        &self,
        team_id: &str,
        state_id: &str,
        delegate_id: &str,
        project_id: Option<&str>,
    ) -> Result<Vec<Issue>, LinearError> {
        let body = match project_id {
            Some(project) => serde_json::json!({
                "query": ISSUES_IN_PROJECT_QUERY,
                "variables": {
                    "teamId": team_id, "stateId": state_id, "delegateId": delegate_id,
                    "projectId": project,
                },
            }),
            None => serde_json::json!({
                "query": ISSUES_QUERY,
                "variables": {
                    "teamId": team_id, "stateId": state_id, "delegateId": delegate_id,
                },
            }),
        };
        parse_issues(&self.post(body).await?)
    }

    /// Issues in `team + state` that carry `label` and are delegated to nobody
    /// — a binding's candidates by trigger label. Read-only.
    pub async fn preview_labelled_issues(
        &self,
        team_id: &str,
        state_id: &str,
        label: &str,
        project_id: Option<&str>,
    ) -> Result<Vec<Issue>, LinearError> {
        let body = serde_json::json!({
            "query": LABELLED_ISSUES_QUERY,
            "variables": {
                "filter": label_trigger_filter(team_id, state_id, label, project_id),
            },
        });
        parse_issues(&self.post(body).await?)
    }

    /// A team's Linear projects (id and name), for the binding form.
    pub async fn team_projects(&self, team_id: &str) -> Result<Vec<LinearProject>, LinearError> {
        let body = serde_json::json!({
            "query": TEAM_PROJECTS_QUERY,
            "variables": { "id": team_id },
        });
        parse_team_projects(&self.post(body).await?)
    }
    /// List an issue's comments (read-only). `issue_id` is the Linear internal
    /// id (the `id` field of a previewed [`Issue`]), not the `COR-12` identifier.
    pub async fn list_comments(&self, issue_id: &str) -> Result<Vec<Comment>, LinearError> {
        let body = serde_json::json!({
            "query": COMMENTS_QUERY,
            "variables": { "id": issue_id },
        });
        parse_comments(&self.post(body).await?)
    }

    /// Every comment on an issue, oldest first, read a page at a time to the
    /// end. `issue` is an id or an identifier (`ECOM-12`). An issue that
    /// doesn't resolve is an error, and so is a thread too long to read whole:
    /// a caller is never handed part of one as if it were all.
    pub async fn list_all_comments(&self, issue: &str) -> Result<Vec<Comment>, LinearError> {
        // 100 pages of 100: far beyond any real thread, and a stop for a
        // cursor that never ends.
        const MAX_PAGES: usize = 100;
        let mut out = Vec::new();
        let mut after: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let body = serde_json::json!({
                "query": ALL_COMMENTS_QUERY,
                "variables": { "id": issue, "after": after },
            });
            let Some((page, next)) = parse_comments_page(&self.post(body).await?)? else {
                return Err(LinearError(format!("no Linear issue `{issue}`")));
            };
            out.extend(page);
            match next {
                Some(cursor) => after = Some(cursor),
                None => {
                    // Oldest first, whatever order the pages came in.
                    out.sort_by(|a, b| a.created_at.cmp(&b.created_at));
                    return Ok(out);
                }
            }
        }
        Err(LinearError(format!(
            "`{issue}` has more than {} comments; refusing to return part of the thread",
            MAX_PAGES * 100
        )))
    }

    /// An issue's linked resources (attachments), read-only. `issue_id` is the
    /// Linear internal id.
    pub async fn list_attachments(
        &self,
        issue_id: &str,
    ) -> Result<Vec<LinkedResource>, LinearError> {
        let body = serde_json::json!({
            "query": ATTACHMENTS_QUERY,
            "variables": { "id": issue_id },
        });
        parse_attachments(&self.post(body).await?)
    }

    /// An epic's sub-issues, in board order.
    ///
    /// The epic orchestrator's only memory: which pieces exist, which column
    /// each is in, and which is next.
    pub async fn list_children(&self, issue_id: &str) -> Result<Vec<SubIssue>, LinearError> {
        let body = serde_json::json!({
            "query": CHILDREN_QUERY,
            "variables": { "id": issue_id },
        });
        parse_children(&self.post(body).await?)
    }

    /// Move an issue to a workflow state (write). `issue_id` is the Linear
    /// internal id (the `id` field from a previewed [`Issue`]), not the
    /// identifier (`COR-12`).
    ///
    /// Linear can assign an unassigned issue to whoever moves it into a started
    /// status (a team setting). Under the app token that is the harness, which
    /// then shows as the issue's *assignee*, its owner, rather than its
    /// delegate; and the triggers, which select on the delegate, stop seeing
    /// it. So an assignee that appears with the move is taken off again. One
    /// the issue already had is never touched.
    pub async fn set_issue_state(&self, issue_id: &str, state_id: &str) -> Result<(), LinearError> {
        self.move_issue(issue_id, state_id, None).await
    }

    /// [`set_issue_state`](Self::set_issue_state), and the cycle with it, in
    /// one update (write).
    ///
    /// `cycle`: `None` leaves the cycle alone, `Some(None)` takes the issue out
    /// of its cycle, and `Some(Some(id))` puts it in that cycle. One update
    /// rather than two, so an issue is never in the new status with the old
    /// cycle.
    pub async fn move_issue(
        &self,
        issue_id: &str,
        state_id: &str,
        cycle: Option<Option<&str>>,
    ) -> Result<(), LinearError> {
        // Unknown (the read failed) is not "unassigned": leave it alone then.
        let before = self.issue_assignee(issue_id).await.ok();
        let body = serde_json::json!({
            "query": "mutation($id:String!,$input:IssueUpdateInput!){ issueUpdate(id:$id, input:$input){ success issue { assignee { id } } } }",
            "variables": { "id": issue_id, "input": move_input(state_id, cycle) },
        });
        let resp = self.post(body).await?;
        expect_mutation_success(&resp, "issueUpdate")?;
        if assigned_by_the_move(before.as_ref(), &resp) {
            // Best effort: the move itself succeeded, which is what the caller asked for.
            let _ = self.clear_assignee(issue_id).await;
        }
        Ok(())
    }

    /// An issue's assignee id, `None` when it has none (read).
    pub async fn issue_assignee(&self, issue_id: &str) -> Result<Option<String>, LinearError> {
        let body = serde_json::json!({
            "query": "query($id:String!){ issue(id:$id){ assignee { id } } }",
            "variables": { "id": issue_id },
        });
        let data: serde_json::Value = gql_data(&self.post(body).await?)?;
        Ok(data["issue"]["assignee"]["id"].as_str().map(str::to_string))
    }

    /// Take an issue's assignee off (write).
    pub async fn clear_assignee(&self, issue_id: &str) -> Result<(), LinearError> {
        let body = serde_json::json!({
            "query": "mutation($id:String!){ issueUpdate(id:$id, input:{assigneeId:null}){ success } }",
            "variables": { "id": issue_id },
        });
        expect_mutation_success(&self.post(body).await?, "issueUpdate")
    }

    /// Delegate an issue to `delegate_id`, the harness's own app user (write).
    ///
    /// For an issue a label started: delegation is what the triggers select on,
    /// so an issue that never got it is invisible to every later column's
    /// trigger (Ready for merge, Changes requested).
    pub async fn set_delegate(&self, issue_id: &str, delegate_id: &str) -> Result<(), LinearError> {
        let body = serde_json::json!({
            "query": "mutation($id:String!,$d:String!){ issueUpdate(id:$id, input:{delegateId:$d}){ success } }",
            "variables": { "id": issue_id, "d": delegate_id },
        });
        expect_mutation_success(&self.post(body).await?, "issueUpdate")
    }

    /// Give up an issue: clear its delegate (write).
    ///
    /// The poller selects on `delegate = the app user`, so this is what takes a
    /// finished issue out of consideration for good. It exists because a
    /// workflow that deliberately leaves an issue where it found it — the epic
    /// supervisor grading a piece that is already `Done` — has no column move to
    /// signal completion with, and the poller would otherwise re-pick it every
    /// tick, forever. Six identical reviews of one merged piece is how that was
    /// found.
    ///
    /// Delegation is how work arrives; releasing it is how the agent says it is
    /// finished. A person can always delegate again, which is the retry.
    pub async fn clear_delegate(&self, issue_id: &str) -> Result<(), LinearError> {
        let body = serde_json::json!({
            "query": "mutation($id:String!){ issueUpdate(id:$id, input:{delegateId:null}){ success } }",
            "variables": { "id": issue_id },
        });
        expect_mutation_success(&self.post(body).await?, "issueUpdate")
    }

    /// Replace an issue's description, set its cycle, or both, in one update,
    /// and change nothing else (write).
    ///
    /// `cycle` reads as in [`move_issue`](Self::move_issue): `None` leaves it,
    /// `Some(None)` takes the issue out of its cycle.
    pub async fn update_issue(
        &self,
        issue_id: &str,
        description_md: Option<&str>,
        cycle: Option<Option<&str>>,
    ) -> Result<(), LinearError> {
        let body = serde_json::json!({
            "query": "mutation($id:String!,$input:IssueUpdateInput!){ issueUpdate(id:$id, input:$input){ success } }",
            "variables": { "id": issue_id, "input": update_input(description_md, cycle) },
        });
        expect_mutation_success(&self.post(body).await?, "issueUpdate")
    }

    /// One of a team's cycles, `None` when the team has no such cycle (read).
    ///
    /// `None` is the answer for `next` before the team has planned one, and
    /// for every cycle in a team with cycles turned off.
    pub async fn find_cycle(
        &self,
        team_id: &str,
        which: CycleRef,
    ) -> Result<Option<Cycle>, LinearError> {
        let body = serde_json::json!({
            "query": CYCLE_QUERY,
            "variables": { "filter": cycle_filter(team_id, which) },
        });
        parse_cycles(&self.post(body).await?).map(|c| c.into_iter().next())
    }

    /// Add a comment to an issue (write).
    pub async fn add_comment(&self, issue_id: &str, body_md: &str) -> Result<(), LinearError> {
        let body = serde_json::json!({
            "query": "mutation($id:String!,$b:String!){ commentCreate(input:{issueId:$id, body:$b}){ success } }",
            "variables": { "id": issue_id, "b": body_md },
        });
        expect_mutation_success(&self.post(body).await?, "commentCreate")
    }

    /// Attach a linked resource (URL) to an issue (write). Shows up under the
    /// issue's "Links" like the auto-linked GitHub PR.
    pub async fn add_attachment(
        &self,
        issue_id: &str,
        url: &str,
        title: &str,
    ) -> Result<(), LinearError> {
        let body = serde_json::json!({
            "query": "mutation($id:String!,$u:String!,$t:String!){ attachmentCreate(input:{issueId:$id, url:$u, title:$t}){ success } }",
            "variables": { "id": issue_id, "u": url, "t": title },
        });
        expect_mutation_success(&self.post(body).await?, "attachmentCreate")
    }

    /// Add a single label to an issue (write) without disturbing its other
    /// labels. `label_id` is the Linear internal id (resolve a name via
    /// [`Self::discover`]).
    pub async fn add_label(&self, issue_id: &str, label_id: &str) -> Result<(), LinearError> {
        let body = serde_json::json!({
            "query": "mutation($id:String!,$l:String!){ issueAddLabel(id:$id, labelId:$l){ success } }",
            "variables": { "id": issue_id, "l": label_id },
        });
        expect_mutation_success(&self.post(body).await?, "issueAddLabel")
    }

    /// Remove a single label from an issue (write). `label_id` is the Linear
    /// internal id (resolve a name via [`Self::discover`]). Used by the Rerun
    /// button to clear a binding's failed-label when re-arming an issue.
    pub async fn remove_label(&self, issue_id: &str, label_id: &str) -> Result<(), LinearError> {
        let body = serde_json::json!({
            "query": "mutation($id:String!,$l:String!){ issueRemoveLabel(id:$id, labelId:$l){ success } }",
            "variables": { "id": issue_id, "l": label_id },
        });
        expect_mutation_success(&self.post(body).await?, "issueRemoveLabel")
    }

    /// Create an issue in `team_id` (write), with an optional initial workflow
    /// state and labels. `state_id` / `label_ids` are Linear internal ids
    /// (resolve label names via [`Self::discover`]). Returns the new issue.
    /// File an issue. `parent_id` makes it a sub-issue of that epic.
    ///
    /// `parentId` is sent as a nullable variable rather than by building two
    /// query strings: Linear treats an explicit `null` as "no parent", which is
    /// what every caller outside the epic orchestrator wants.
    pub async fn create_issue(
        &self,
        team_id: &str,
        title: &str,
        description: &str,
        state_id: Option<&str>,
        label_ids: &[String],
        parent_id: Option<&str>,
    ) -> Result<CreatedIssue, LinearError> {
        let body = serde_json::json!({
            "query": "mutation($t:String!,$ti:String!,$d:String!,$s:String,$l:[String!],$p:String){ \
                issueCreate(input:{teamId:$t, title:$ti, description:$d, stateId:$s, labelIds:$l, parentId:$p}){ \
                success issue { id identifier url } } }",
            "variables": {
                "t": team_id, "ti": title, "d": description,
                "s": state_id, "l": label_ids, "p": parent_id,
            },
        });
        parse_created_issue(&self.post(body).await?)
    }
}

/// Parse an `issueCreate` mutation response into a [`CreatedIssue`].
fn parse_created_issue(json: &[u8]) -> Result<CreatedIssue, LinearError> {
    #[derive(Deserialize)]
    struct Data {
        #[serde(rename = "issueCreate")]
        issue_create: Payload,
    }
    #[derive(Deserialize)]
    struct Payload {
        success: bool,
        issue: Option<Node>,
    }
    #[derive(Deserialize)]
    struct Node {
        id: String,
        identifier: String,
        url: String,
    }
    let data: Data = gql_data(json)?;
    if !data.issue_create.success {
        return Err(LinearError("issueCreate did not report success".into()));
    }
    data.issue_create
        .issue
        .map(|n| CreatedIssue {
            id: n.id,
            identifier: n.identifier,
            url: n.url,
        })
        .ok_or_else(|| LinearError("issueCreate returned no issue".into()))
}

/// Whether a credential may open an agent session at all.
///
/// `agentSessionCreateOnIssue` attributes the session to the caller, so a
/// personal API key would open one belonging to the human who minted it. Refusing
/// here beats spending a round-trip to be told no, and the caller falls back to
/// plain comments. Split out as a plain function so the rule is unit-testable
/// without HTTP, like the parsers in this module.
fn session_auth_check(auth: &LinearAuth) -> Result<(), LinearError> {
    if auth.is_app_actor() {
        return Ok(());
    }
    Err(LinearError(
        "agent sessions need the workspace connected as an app (OAuth); \
         a personal API key cannot open one"
            .into(),
    ))
}

/// Parse an `agentSessionCreateOnIssue` response into the new session's id.
pub fn parse_created_session(json: &[u8]) -> Result<String, LinearError> {
    #[derive(Deserialize)]
    struct Data {
        #[serde(rename = "agentSessionCreateOnIssue")]
        create: Payload,
    }
    #[derive(Deserialize)]
    struct Payload {
        success: bool,
        #[serde(default, rename = "agentSession")]
        agent_session: Option<Node>,
    }
    #[derive(Deserialize)]
    struct Node {
        id: String,
    }
    // `agentSession` is non-null in the schema, but treat it as optional so a
    // shape change degrades to an error rather than a deserialize panic.
    let data: Data = gql_data(json)?;
    if !data.create.success {
        return Err(LinearError(
            "agentSessionCreate did not report success".into(),
        ));
    }
    data.create
        .agent_session
        .map(|n| n.id)
        .ok_or_else(|| LinearError("agentSessionCreate returned no session".into()))
}

// ── Listing a team's issues, and labelling one ───────────────────────────────

// One page of a team's issues, newest first, for a workflow that triages them.
// The filter is built by `IssueQuery::filter`; label filtering is done here
// rather than in Linear, because "no label starting with `wayfinder:`" is not
// something `IssueFilter` can say.
//
// Kept well under Linear's per-query complexity cap: a connection costs its
// page size times what each node asks for, and an unbounded `labels` defaults
// to 50 per issue — 50 issues × 50 labels × a parent each is a query Linear
// may refuse outright. 25 issues a page and 20 labels an issue is plenty for
// triage, and a page is just one more request.
const TEAM_ISSUES_QUERY: &str = r#"
query TeamIssues($filter: IssueFilter!, $first: Int!, $after: String) {
  issues(filter: $filter, first: $first, after: $after) {
    nodes {
      id identifier title description url createdAt priority
      state { name }
      assignee { name email }
      labels(first: 20) { nodes { name parent { name } } }
      cycle { id number startsAt endsAt }
    }
    pageInfo { hasNextPage endCursor }
  }
}"#;

// Workspace members with one email, deactivated ones included so a refusal can
// say which it is. Linear matches emails case-insensitively; so does this.
const USERS_BY_EMAIL_QUERY: &str = r#"
query UsersByEmail($email: String!) {
  users(filter: { email: { eqIgnoreCase: $email } }, includeDisabled: true, first: 5) {
    nodes { id email active }
  }
}"#;

// An issue's team and current labels, by id or `ECOM-12` identifier — what
// adding and removing labels needs to know first.
const ISSUE_LABELS_QUERY: &str = r#"
query IssueLabels($id: String!) {
  issue(id: $id) {
    id identifier
    team { id }
    labels { nodes { id name } }
  }
}"#;

// Labels with one name, team or workspace. Never created: an unknown name is
// an error the workflow's author fixes.
const LABELS_NAMED_QUERY: &str = r#"
query LabelsNamed($name: String!) {
  issueLabels(filter: { name: { eqIgnoreCase: $name } }, first: 20) {
    nodes { id name isGroup team { id } }
  }
}"#;

// One team cycle by filter: the current one, the next one, or a number.
const CYCLE_QUERY: &str = r#"
query Cycle($filter: CycleFilter!) {
  cycles(filter: $filter, first: 1) {
    nodes { id number startsAt endsAt }
  }
}"#;

/// The `CycleFilter` for `which` of `team_id`'s cycles.
fn cycle_filter(team_id: &str, which: CycleRef) -> serde_json::Value {
    let mut filter = which.filter();
    filter["team"] = serde_json::json!({ "id": { "eq": team_id } });
    filter
}

/// The cycles a [`CYCLE_QUERY`] answer holds.
pub fn parse_cycles(json: &[u8]) -> Result<Vec<Cycle>, LinearError> {
    #[derive(Deserialize)]
    struct Data {
        cycles: Nodes,
    }
    #[derive(Deserialize)]
    struct Nodes {
        nodes: Vec<CycleWire>,
    }
    let data: Data = gql_data(json)?;
    Ok(data.cycles.nodes.into_iter().map(Cycle::from).collect())
}

/// The `IssueUpdateInput` for a status move, with the cycle when one is given.
fn move_input(state_id: &str, cycle: Option<Option<&str>>) -> serde_json::Value {
    let mut input = update_input(None, cycle);
    input["stateId"] = serde_json::json!(state_id);
    input
}

/// The `IssueUpdateInput` that sets only what is given. An absent key leaves
/// that field as it is, which is what keeps the rest of the issue untouched.
fn update_input(description_md: Option<&str>, cycle: Option<Option<&str>>) -> serde_json::Value {
    let mut input = serde_json::json!({});
    if let Some(description) = description_md {
        input["description"] = serde_json::json!(description);
    }
    if let Some(cycle) = cycle {
        // `null` is how Linear is told to take the issue out of its cycle.
        input["cycleId"] = serde_json::json!(cycle);
    }
    input
}

/// Whose issues [`IssueQuery`] asks for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AssigneeFilter {
    /// Anyone's, or nobody's.
    #[default]
    Any,
    /// Only issues nobody is assigned to.
    Unassigned,
    /// Only issues assigned to this email address.
    Email(String),
}

/// Which of a team's issues to list.
#[derive(Debug, Clone, Default)]
pub struct IssueQuery {
    pub team_id: String,
    /// Only issues in this workflow state.
    pub state_id: Option<String>,
    pub assignee: AssigneeFilter,
    /// Only issues carrying **every** one of these labels (patterns — see
    /// [`label_matches`]).
    pub with_labels: Vec<String>,
    /// Only issues carrying **none** of these labels (patterns).
    pub without_labels: Vec<String>,
    /// Only issues in this cycle, or in none.
    pub cycle: CycleFilter,
    /// At most this many issues, after label filtering.
    pub limit: usize,
}

impl IssueQuery {
    /// The part of the query Linear filters on itself.
    fn filter(&self) -> serde_json::Value {
        let mut filter = serde_json::json!({ "team": { "id": { "eq": self.team_id } } });
        if let Some(state) = &self.state_id {
            filter["state"] = serde_json::json!({ "id": { "eq": state } });
        }
        match &self.assignee {
            AssigneeFilter::Any => {}
            AssigneeFilter::Unassigned => {
                filter["assignee"] = serde_json::json!({ "null": true });
            }
            AssigneeFilter::Email(email) => {
                filter["assignee"] = serde_json::json!({ "email": { "eqIgnoreCase": email } });
            }
        }
        match self.cycle {
            CycleFilter::Any => {}
            CycleFilter::None => filter["cycle"] = serde_json::json!({ "null": true }),
            CycleFilter::In(which) => filter["cycle"] = which.filter(),
        }
        filter
    }

    /// Whether an issue passes the label filters.
    fn keeps(&self, issue: &TeamIssue) -> bool {
        let has = |pattern: &str| {
            issue
                .labels
                .iter()
                .zip(&issue.label_groups)
                .any(|(name, group)| label_matches(pattern, name, group.as_deref()))
        };
        self.with_labels.iter().all(|p| has(p)) && !self.without_labels.iter().any(|p| has(p))
    }
}

/// Whether `pattern` names a label: its name, or the name of the group it is
/// in, ignoring case. A trailing `*` matches any rest, so `wayfinder:*` catches
/// `wayfinder:blocked` and `harness*` catches a `harness` group's labels.
pub fn label_matches(pattern: &str, name: &str, group: Option<&str>) -> bool {
    let pattern = pattern.trim().to_lowercase();
    let one = |candidate: &str| {
        let candidate = candidate.to_lowercase();
        match pattern.strip_suffix('*') {
            Some(prefix) => candidate.starts_with(prefix),
            None => candidate == pattern,
        }
    };
    !pattern.is_empty() && (one(name) || group.is_some_and(one))
}

/// One issue as [`LinearClient::team_issues`] lists it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TeamIssue {
    pub id: String,
    pub identifier: String,
    pub title: String,
    pub description: String,
    pub url: Option<String>,
    pub state: Option<String>,
    pub assignee: Option<String>,
    pub labels: Vec<String>,
    /// The group each of `labels` is in, in the same order. Read by the label
    /// filters, not printed.
    #[serde(skip)]
    pub label_groups: Vec<Option<String>>,
    pub created_at: Option<String>,
    /// Linear's priority: 1 Urgent, 2 High, 3 Medium, 4 Low, 0 none. Note
    /// that 0 sorts first in a plain ascending sort.
    pub priority: u8,
    /// The cycle the issue is in, `None` when it is in none.
    pub cycle: Option<Cycle>,
}

/// One page of [`TEAM_ISSUES_QUERY`]: the issues and the cursor after them.
pub fn parse_team_issues(json: &[u8]) -> Result<(Vec<TeamIssue>, Option<String>), LinearError> {
    #[derive(Deserialize)]
    struct Data {
        issues: Page,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Page {
        nodes: Vec<Node>,
        page_info: PageInfo,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct PageInfo {
        has_next_page: bool,
        end_cursor: Option<String>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Node {
        id: String,
        identifier: String,
        title: String,
        #[serde(default)]
        description: Option<String>,
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        created_at: Option<String>,
        /// A GraphQL `Float` in Linear's schema, though only 0–4 occur.
        #[serde(default)]
        priority: f64,
        #[serde(default)]
        state: Option<Named>,
        #[serde(default)]
        assignee: Option<UserWire>,
        #[serde(default)]
        labels: Option<Labels>,
        #[serde(default)]
        cycle: Option<CycleWire>,
    }
    #[derive(Deserialize)]
    struct Named {
        name: String,
    }
    #[derive(Deserialize)]
    struct Labels {
        nodes: Vec<LabelNode>,
    }
    #[derive(Deserialize)]
    struct LabelNode {
        name: String,
        #[serde(default)]
        parent: Option<Named>,
    }
    let data: Data = gql_data(json)?;
    let next = data
        .issues
        .page_info
        .has_next_page
        .then_some(data.issues.page_info.end_cursor)
        .flatten();
    let issues = data
        .issues
        .nodes
        .into_iter()
        .map(|n| {
            let labels = n.labels.map(|l| l.nodes).unwrap_or_default();
            TeamIssue {
                id: n.id,
                identifier: n.identifier,
                title: n.title,
                description: n.description.unwrap_or_default(),
                url: n.url,
                state: n.state.map(|s| s.name),
                assignee: n.assignee.and_then(|a| a.email.or(a.name)),
                label_groups: labels
                    .iter()
                    .map(|l| l.parent.as_ref().map(|p| p.name.clone()))
                    .collect(),
                labels: labels.into_iter().map(|l| l.name).collect(),
                created_at: n.created_at,
                priority: n.priority.round().clamp(0.0, 4.0) as u8,
                cycle: n.cycle.map(Cycle::from),
            }
        })
        .collect();
    Ok((issues, next))
}

/// An issue's id, team and current labels (id, name).
#[derive(Debug, Clone, PartialEq)]
pub struct IssueLabels {
    pub id: String,
    pub identifier: String,
    pub team_id: Option<String>,
    pub labels: Vec<(String, String)>,
}

pub fn parse_issue_labels(json: &[u8]) -> Result<IssueLabels, LinearError> {
    #[derive(Deserialize)]
    struct Data {
        #[serde(default)]
        issue: Option<Node>,
    }
    #[derive(Deserialize)]
    struct Node {
        id: String,
        identifier: String,
        #[serde(default)]
        team: Option<IdRef>,
        #[serde(default)]
        labels: Option<Labels>,
    }
    #[derive(Deserialize)]
    struct IdRef {
        id: String,
    }
    #[derive(Deserialize)]
    struct Labels {
        nodes: Vec<LabelWire>,
    }
    #[derive(Deserialize)]
    struct LabelWire {
        id: String,
        name: String,
    }
    let data: Data = gql_data(json)?;
    let issue = data
        .issue
        .ok_or_else(|| LinearError("Linear has no such issue".into()))?;
    Ok(IssueLabels {
        id: issue.id,
        identifier: issue.identifier,
        team_id: issue.team.map(|t| t.id),
        labels: issue
            .labels
            .map(|l| l.nodes.into_iter().map(|l| (l.id, l.name)).collect())
            .unwrap_or_default(),
    })
}

/// The label `name` an issue in `team_id` can carry: the team's own if it has
/// one, else the workspace's. Group labels are skipped — Linear won't put one
/// on an issue. `None` when there is no such label.
pub fn pick_label(json: &[u8], team_id: Option<&str>) -> Result<Option<String>, LinearError> {
    #[derive(Deserialize)]
    struct Data {
        #[serde(rename = "issueLabels")]
        labels: Nodes,
    }
    #[derive(Deserialize)]
    struct Nodes {
        nodes: Vec<Node>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Node {
        id: String,
        #[serde(default)]
        is_group: bool,
        #[serde(default)]
        team: Option<IdRef>,
    }
    #[derive(Deserialize)]
    struct IdRef {
        id: String,
    }
    let data: Data = gql_data(json)?;
    let usable: Vec<Node> = data
        .labels
        .nodes
        .into_iter()
        .filter(|n| !n.is_group)
        .collect();
    let own = usable
        .iter()
        .find(|n| n.team.as_ref().map(|t| t.id.as_str()) == team_id && team_id.is_some());
    let workspace = usable.iter().find(|n| n.team.is_none());
    Ok(own.or(workspace).map(|n| n.id.clone()))
}

impl LinearClient {
    /// A team's issues, newest first, filtered as `query` says. Read-only.
    ///
    /// Label filters are applied after Linear answers, so this pages on until
    /// it has `query.limit` survivors or has looked at [`MAX_SCANNED`] issues.
    pub async fn team_issues(&self, query: &IssueQuery) -> Result<Vec<TeamIssue>, LinearError> {
        const PAGE: usize = 25;
        let filter = query.filter();
        let mut out = Vec::new();
        let mut after: Option<String> = None;
        let mut scanned = 0;
        while out.len() < query.limit && scanned < MAX_SCANNED {
            let body = serde_json::json!({
                "query": TEAM_ISSUES_QUERY,
                "variables": { "filter": filter, "first": PAGE, "after": after },
            });
            let (page, next) = parse_team_issues(&self.post(body).await?)?;
            scanned += page.len();
            out.extend(page.into_iter().filter(|i| query.keeps(i)));
            match next {
                Some(cursor) => after = Some(cursor),
                None => break,
            }
        }
        out.truncate(query.limit);
        Ok(out)
    }

    /// An issue's id, team and labels. `issue` is an id or an identifier.
    pub async fn issue_labels(&self, issue: &str) -> Result<IssueLabels, LinearError> {
        let body = serde_json::json!({
            "query": ISSUE_LABELS_QUERY,
            "variables": { "id": issue },
        });
        parse_issue_labels(&self.post(body).await?)
    }

    /// The id of the existing label `name` usable in `team_id`, if there is one.
    pub async fn find_label(
        &self,
        name: &str,
        team_id: Option<&str>,
    ) -> Result<Option<String>, LinearError> {
        let body = serde_json::json!({
            "query": LABELS_NAMED_QUERY,
            "variables": { "name": name.trim() },
        });
        pick_label(&self.post(body).await?, team_id)
    }

    /// The workspace member with `email`, active or not; `None` when there is
    /// nobody with it (read).
    pub async fn user_by_email(&self, email: &str) -> Result<Option<LinearUser>, LinearError> {
        let body = serde_json::json!({
            "query": USERS_BY_EMAIL_QUERY,
            "variables": { "email": email.trim() },
        });
        parse_user_by_email(&self.post(body).await?, email)
    }

    /// Set an issue's assignee, or clear it with `None` (write).
    pub async fn set_assignee(
        &self,
        issue_id: &str,
        user_id: Option<&str>,
    ) -> Result<(), LinearError> {
        let body = serde_json::json!({
            "query": "mutation($id:String!,$a:String){ issueUpdate(id:$id, input:{assigneeId:$a}){ success } }",
            "variables": { "id": issue_id, "a": user_id },
        });
        expect_mutation_success(&self.post(body).await?, "issueUpdate")
    }

    /// Assign `issue` (an id or identifier) to the member with an email, or to
    /// nobody. Every lookup comes before the write, so an unknown issue or
    /// person, or a deactivated one, changes nothing.
    pub async fn assign(&self, issue: &str, who: &Assignee) -> Result<Assigned, AssignError> {
        let found = self.issue_labels(issue).await.map_err(AssignError::Issue)?;
        let user = match who {
            Assignee::Nobody => None,
            Assignee::Email(email) => {
                let user = self
                    .user_by_email(email)
                    .await
                    .map_err(AssignError::Linear)?
                    .ok_or_else(|| AssignError::UnknownUser(email.trim().to_string()))?;
                if !user.active {
                    return Err(AssignError::Deactivated(user.email));
                }
                Some(user)
            }
        };
        self.set_assignee(&found.id, user.as_ref().map(|u| u.id.as_str()))
            .await
            .map_err(AssignError::Linear)?;
        Ok(Assigned {
            issue: found.identifier,
            assignee: user.map(|u| u.email),
        })
    }
}

/// Who an issue is assigned to by [`LinearClient::assign`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Assignee {
    /// A workspace member, by email.
    Email(String),
    /// Nobody: the assignee is cleared.
    Nobody,
}

impl Assignee {
    /// `none` (any case) clears; anything else is an email.
    pub fn parse(value: &str) -> Result<Self, String> {
        let v = value.trim();
        if v.is_empty() {
            return Err("name an assignee: an email address, or `none` to clear it".into());
        }
        if v.eq_ignore_ascii_case("none") {
            return Ok(Self::Nobody);
        }
        if !v.contains('@') {
            return Err(format!(
                "`{v}` is not an email address; give the person's Linear email, or `none`"
            ));
        }
        Ok(Self::Email(v.to_string()))
    }
}

/// What [`LinearClient::assign`] did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Assigned {
    /// The issue's identifier, e.g. `ECOM-12`.
    pub issue: String,
    /// The new assignee's email; `None` when it was cleared.
    pub assignee: Option<String>,
}

/// Why [`LinearClient::assign`] changed nothing.
#[derive(Debug)]
pub enum AssignError {
    /// The issue couldn't be read (unknown, or not in this workspace).
    Issue(LinearError),
    /// Nobody in the workspace has this email.
    UnknownUser(String),
    /// The member with this email is deactivated.
    Deactivated(String),
    /// A lookup or the write failed at Linear.
    Linear(LinearError),
}

impl std::fmt::Display for AssignError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Issue(e) => write!(f, "{}", e.0),
            Self::UnknownUser(email) => write!(
                f,
                "nobody in this Linear workspace has the email {email}; nothing was changed"
            ),
            Self::Deactivated(email) => write!(
                f,
                "{email} is deactivated in Linear, so can't be assigned; nothing was changed"
            ),
            Self::Linear(e) => write!(f, "{}", e.0),
        }
    }
}

/// A workspace member, as [`LinearClient::user_by_email`] finds them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinearUser {
    pub id: String,
    pub email: String,
    pub active: bool,
}

/// The member with `email` out of a [`USERS_BY_EMAIL_QUERY`] answer. An
/// active member wins over a deactivated one with the same email.
pub fn parse_user_by_email(json: &[u8], email: &str) -> Result<Option<LinearUser>, LinearError> {
    #[derive(Deserialize)]
    struct Data {
        users: Conn<Node>,
    }
    #[derive(Deserialize)]
    struct Node {
        id: String,
        #[serde(default)]
        email: Option<String>,
        #[serde(default)]
        active: bool,
    }
    let data: Data = gql_data(json)?;
    let wanted = email.trim();
    let mut matches: Vec<LinearUser> = data
        .users
        .nodes
        .into_iter()
        .filter_map(|n| {
            let e = n.email?;
            e.eq_ignore_ascii_case(wanted).then_some(LinearUser {
                id: n.id,
                email: e,
                active: n.active,
            })
        })
        .collect();
    matches.sort_by_key(|u| !u.active);
    Ok(matches.into_iter().next())
}

/// How many issues [`LinearClient::team_issues`] looks at before giving up on
/// filling its limit — a team with thousands of labelled issues should not
/// turn one listing into a hundred requests.
pub const MAX_SCANNED: usize = 500;

/// Check a mutation response reported `{ <field>: { success: true } }`.
/// Whether a state move gave the issue an assignee it did not have: `before` is
/// the assignee read just before the move (`None` when that read failed, which
/// counts as unknown, not as unassigned), `resp` the move's response, which
/// carries the assignee after it.
fn assigned_by_the_move(before: Option<&Option<String>>, resp: &[u8]) -> bool {
    let Some(None) = before else {
        return false;
    };
    gql_data::<serde_json::Value>(resp)
        .ok()
        .and_then(|d| {
            d["issueUpdate"]["issue"]["assignee"]["id"]
                .as_str()
                .map(str::to_string)
        })
        .is_some()
}

fn expect_mutation_success(json: &[u8], field: &str) -> Result<(), LinearError> {
    let data: serde_json::Value = gql_data(json)?;
    let ok = data
        .get(field)
        .and_then(|f| f.get("success"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if ok {
        Ok(())
    } else {
        Err(LinearError(format!("{field} did not report success")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one_team(name: &str) -> Discovery {
        Discovery {
            teams: vec![Team {
                id: "t1".into(),
                name: name.into(),
                key: "T".into(),
                states: vec![],
                labels: vec![],
            }],
        }
    }

    #[test]
    fn discovery_cache_serves_within_ttl_and_expires_after() {
        let cache = DiscoveryCache::new();
        let key = DiscoveryCache::key(&LinearAuth::OauthToken("a".into()));
        let t0 = std::time::Instant::now();

        assert!(cache.get(key, t0).is_none(), "empty cache misses");
        cache.put(key, t0, one_team("first"));

        let hit = cache
            .get(key, t0 + DISCOVERY_TTL / 2)
            .expect("fresh entry hits");
        assert_eq!(hit.teams[0].name, "first");
        assert!(
            cache.get(key, t0 + DISCOVERY_TTL).is_none(),
            "an entry exactly TTL old is stale"
        );
    }

    #[test]
    fn discovery_cache_never_crosses_credentials() {
        let cache = DiscoveryCache::new();
        let now = std::time::Instant::now();
        let app = DiscoveryCache::key(&LinearAuth::OauthToken("tok".into()));
        // Same secret, different scheme: a different Authorization value.
        let key = DiscoveryCache::key(&LinearAuth::PersonalKey("tok".into()));
        assert_ne!(app, key);

        cache.put(app, now, one_team("app"));
        assert!(cache.get(key, now).is_none());
    }

    #[test]
    fn discovery_cache_prunes_expired_entries_on_put() {
        let cache = DiscoveryCache::new();
        let t0 = std::time::Instant::now();
        let old = DiscoveryCache::key(&LinearAuth::OauthToken("old".into()));
        let new = DiscoveryCache::key(&LinearAuth::OauthToken("new".into()));

        cache.put(old, t0, one_team("old"));
        cache.put(new, t0 + DISCOVERY_TTL, one_team("new"));

        let entries = cache.entries.lock().unwrap();
        assert!(!entries.contains_key(&old), "the stale slot is gone");
        assert!(entries.contains_key(&new));
    }

    #[test]
    fn oauth_tokens_are_bearer_personal_keys_are_verbatim() {
        // The whole point of the OAuth switch: an app-actor token must go out as
        // `Bearer …`, while a legacy personal key is sent raw (Linear rejects a
        // `Bearer`-prefixed personal key).
        let oauth = LinearAuth::OauthToken("lin_oauth_abc".into());
        assert_eq!(oauth.header_value(), "Bearer lin_oauth_abc");
        assert!(oauth.is_app_actor());

        let personal = LinearAuth::PersonalKey("lin_api_xyz".into());
        assert_eq!(personal.header_value(), "lin_api_xyz");
        assert!(!personal.is_app_actor());

        // `new` stays the legacy personal-key constructor.
        assert!(!LinearClient::new("lin_api_xyz").auth.is_app_actor());
        assert!(LinearClient::with_auth(LinearAuth::OauthToken("t".into()))
            .auth
            .is_app_actor());
    }

    #[test]
    fn parse_agent_session_event_reads_a_delegation() {
        let json = br#"{
            "type":"AgentSessionEvent","action":"created",
            "promptContext":"Formatted context for the session",
            "guidance":"Always open a PR",
            "agentSession":{"id":"sess-1","issue":{
                "id":"iss-1","identifier":"COR-12","title":"Fix the thing",
                "description":"The thing is broken."}}}"#;
        let ev = parse_agent_session_event(json).unwrap().unwrap();
        assert_eq!(ev.action, AgentSessionAction::Created);
        assert_eq!(ev.session_id, "sess-1");
        assert_eq!(ev.issue_id.as_deref(), Some("iss-1"));
        assert_eq!(ev.issue_identifier.as_deref(), Some("COR-12"));
        assert_eq!(ev.issue_title.as_deref(), Some("Fix the thing"));
        assert_eq!(ev.guidance.as_deref(), Some("Always open a PR"));
        // The issue's own description is the preferred task text.
        assert_eq!(ev.task_text(), Some("The thing is broken."));
    }

    #[test]
    fn a_mention_is_told_from_a_delegation() {
        // A mention in a new comment: the root comment is the person's own.
        let mention = br#"{
            "type":"AgentSessionEvent","action":"created",
            "agentSession":{"id":"s1","creatorId":"u-mark",
                "creator":{"id":"u-mark","name":"Mark","email":"mnl@dilling.com"},
                "comment":{"body":"@ai-harness which PR should I test?","userId":"u-mark"}}}"#;
        let ev = parse_agent_session_event(mention).unwrap().unwrap();
        assert_eq!(ev.opened_by_mention(), Some(true));
        assert_eq!(
            ev.creator.as_ref().and_then(|c| c.email.as_deref()),
            Some("mnl@dilling.com")
        );

        // A delegation: the thread is Linear's own, not the creator's.
        let delegation = br#"{
            "type":"AgentSessionEvent","action":"created",
            "agentSession":{"id":"s2","creatorId":"u-mark",
                "comment":{"body":"This thread is for an agent session with aiharness.",
                           "userId":"u-linear"}}}"#;
        let ev = parse_agent_session_event(delegation).unwrap().unwrap();
        assert_eq!(ev.opened_by_mention(), Some(false));

        // A mention in a reply inside a thread.
        let in_thread = br#"{
            "type":"AgentSessionEvent","action":"created","previousComments":[{"body":"hi"}],
            "agentSession":{"id":"s3"}}"#;
        let ev = parse_agent_session_event(in_thread).unwrap().unwrap();
        assert_eq!(ev.opened_by_mention(), Some(true));

        // Nothing to go on: the caller asks the issue.
        let sparse =
            br#"{"type":"AgentSessionEvent","action":"created","agentSession":{"id":"s4"}}"#;
        let ev = parse_agent_session_event(sparse).unwrap().unwrap();
        assert_eq!(ev.opened_by_mention(), None);
    }

    #[test]
    fn a_follow_up_names_its_author_and_reads_content_body() {
        let json = br#"{
            "type":"AgentSessionEvent","action":"prompted",
            "agentSession":{"id":"s"},
            "agentActivity":{"userId":"u-mark","content":{"type":"prompt","body":"yes"}}}"#;
        let ev = parse_agent_session_event(json).unwrap().unwrap();
        assert_eq!(ev.prompt_author_id.as_deref(), Some("u-mark"));
        assert_eq!(ev.prompt_body.as_deref(), Some("yes"));
    }

    #[test]
    fn a_user_is_read_with_their_email() {
        let p =
            parse_user(br#"{"data":{"user":{"id":"u","name":"Mark","email":"m@x.dk"}}}"#).unwrap();
        assert_eq!(p.email.as_deref(), Some("m@x.dk"));
        assert!(parse_user(br#"{"data":{"user":null}}"#).is_err());
    }

    #[test]
    fn parse_agent_session_event_reads_a_follow_up_prompt() {
        let json = br#"{
            "type":"AgentSessionEvent","action":"prompted",
            "agentSession":{"id":"sess-2"},
            "agentActivity":{"body":"Also update the docs"}}"#;
        let ev = parse_agent_session_event(json).unwrap().unwrap();
        assert_eq!(ev.action, AgentSessionAction::Prompted);
        assert_eq!(ev.session_id, "sess-2");
        assert_eq!(ev.prompt_body.as_deref(), Some("Also update the docs"));
        assert_eq!(ev.issue_id, None);
    }

    #[test]
    fn parse_agent_session_event_tolerates_sparse_and_unknown_payloads() {
        // A mention in a thread: comment, no issue description. Falls back
        // through prompt_context to the comment body for the task text.
        let json = br#"{
            "type":"AgentSessionEvent","action":"created",
            "agentSession":{"id":"s","comment":{"body":"@harness please look"},
                            "issue":{"id":"i"}},
            "somethingLinearAddedLater":{"nested":true}}"#;
        let ev = parse_agent_session_event(json).unwrap().unwrap();
        assert_eq!(ev.task_text(), Some("@harness please look"));
        assert_eq!(ev.issue_id.as_deref(), Some("i"));
        assert_eq!(ev.issue_description, None);

        // An empty description must not win over the comment body.
        let json = br#"{"type":"AgentSessionEvent","action":"created",
            "agentSession":{"id":"s","comment":{"body":"use this"},
                            "issue":{"description":"   "}}}"#;
        assert_eq!(
            parse_agent_session_event(json)
                .unwrap()
                .unwrap()
                .task_text(),
            Some("use this")
        );

        // An unknown action parses (callers ignore it) rather than failing.
        let json = br#"{"type":"AgentSessionEvent","action":"resumed",
            "agentSession":{"id":"s"}}"#;
        assert_eq!(
            parse_agent_session_event(json).unwrap().unwrap().action,
            AgentSessionAction::Other("resumed".into())
        );
    }

    #[test]
    fn parse_agent_session_event_ignores_other_webhook_types() {
        // Linear delivers Issue/Comment/OAuthApp events to the same endpoint.
        let json = br#"{"type":"Issue","action":"update","data":{"id":"x"}}"#;
        assert!(parse_agent_session_event(json).unwrap().is_none());
        // AppUserNotification is the older agent webhook — also not ours.
        let json = br#"{"type":"AppUserNotification","appUserId":"u"}"#;
        assert!(parse_agent_session_event(json).unwrap().is_none());
    }

    #[test]
    fn parse_agent_session_event_rejects_unusable_payloads() {
        // No session id → nothing to acknowledge into.
        let json = br#"{"type":"AgentSessionEvent","action":"created","agentSession":{}}"#;
        assert!(parse_agent_session_event(json).is_err());
        // Missing action.
        let json = br#"{"type":"AgentSessionEvent","agentSession":{"id":"s"}}"#;
        assert!(parse_agent_session_event(json).is_err());
        assert!(parse_agent_session_event(b"not json").is_err());
    }

    #[test]
    fn agent_activity_content_matches_linear_shapes() {
        assert_eq!(
            AgentActivity::Thought {
                body: "looking".into()
            }
            .content(),
            serde_json::json!({ "type": "thought", "body": "looking" })
        );
        assert_eq!(
            AgentActivity::Response {
                body: "opened PR".into()
            }
            .content(),
            serde_json::json!({ "type": "response", "body": "opened PR" })
        );
        assert_eq!(
            AgentActivity::Error {
                body: "run failed".into()
            }
            .content(),
            serde_json::json!({ "type": "error", "body": "run failed" })
        );
        // `result` is omitted while a step is still in flight, present after.
        assert_eq!(
            AgentActivity::Action {
                action: "run".into(),
                parameter: "idea-to-pr".into(),
                result: None,
            }
            .content(),
            serde_json::json!({ "type": "action", "action": "run", "parameter": "idea-to-pr" })
        );
        assert_eq!(
            AgentActivity::Action {
                action: "run".into(),
                parameter: "idea-to-pr".into(),
                result: Some("done".into()),
            }
            .content(),
            serde_json::json!({
                "type": "action", "action": "run",
                "parameter": "idea-to-pr", "result": "done"
            })
        );
    }

    /// The case the whole feature exists for: one person delegates an issue and
    /// a different person later drags it into the column the poller watches.
    /// The second run belongs to the second person.
    #[test]
    fn initiator_prefers_who_moved_it_over_who_it_is_assigned_to() {
        let json = br#"{"data":{"issue":{
            "assignee":{"id":"u-andrius","name":"Andrius","email":"andrius@x.com"},
            "history":{"nodes":[
              {"createdAt":"2026-09-01T10:00:00Z","toState":{"id":"s-review"},
               "actor":{"id":"u-andrius","name":"Andrius","email":"andrius@x.com"}},
              {"createdAt":"2026-09-08T09:00:00Z","toState":{"id":"s-changes"},
               "actor":{"id":"u-mark","name":"Mark","email":"mark@x.com"}}
            ]}
        }}}"#;
        let got = super::parse_issue_initiator(json, Some("s-changes"), None).unwrap();
        assert_eq!(
            got.assignee.as_ref().unwrap().name.as_deref(),
            Some("Andrius")
        );
        assert_eq!(
            got.best().unwrap().email.as_deref(),
            Some("mark@x.com"),
            "the person who asked for this run is the one who moved it"
        );
    }

    /// The harness moves issues itself — to in-progress on pickup, onward at
    /// completion — so its own transitions are in the same history. Crediting
    /// it would break attribution on exactly the issues it works hardest.
    #[test]
    fn initiator_ignores_the_harnesss_own_status_moves() {
        let json = br#"{"data":{"issue":{
            "assignee":{"id":"u-andrius","name":"Andrius","email":"andrius@x.com"},
            "history":{"nodes":[
              {"createdAt":"2026-09-08T09:00:00Z","toState":{"id":"s-todo"},
               "actor":{"id":"u-mark","name":"Mark","email":"mark@x.com"}},
              {"createdAt":"2026-09-09T09:00:00Z","toState":{"id":"s-todo"},
               "actor":{"id":"app-harness","name":"AI Harness","email":null}}
            ]}
        }}}"#;
        let got = super::parse_issue_initiator(json, Some("s-todo"), Some("app-harness")).unwrap();
        assert_eq!(
            got.best().unwrap().email.as_deref(),
            Some("mark@x.com"),
            "the harness's own move must not outrank the human's"
        );
    }

    /// Linear reports an OAuth app's actions under `botActor`, leaving `actor`
    /// null — so a null actor is a machine, never the human we want.
    #[test]
    fn initiator_skips_entries_with_no_actor_and_falls_back_to_assignee() {
        let json = br#"{"data":{"issue":{
            "assignee":{"id":"u-andrius","name":"Andrius","email":"andrius@x.com"},
            "history":{"nodes":[
              {"createdAt":"2026-09-09T09:00:00Z","toState":{"id":"s-todo"},"actor":null}
            ]}
        }}}"#;
        let got = super::parse_issue_initiator(json, Some("s-todo"), None).unwrap();
        assert_eq!(got.moved_into_state, None);
        assert_eq!(got.best().unwrap().email.as_deref(), Some("andrius@x.com"));
    }

    /// The webhook asks only for the assignee: delegation is itself the
    /// trigger, and Linear makes the delegator the assignee.
    #[test]
    fn initiator_without_a_state_reads_only_the_assignee() {
        let json = br#"{"data":{"issue":{
            "assignee":{"id":"u-andrius","name":"Andrius","email":"andrius@x.com"},
            "history":{"nodes":[
              {"createdAt":"2026-09-09T09:00:00Z","toState":{"id":"s-todo"},
               "actor":{"id":"u-mark","name":"Mark","email":"mark@x.com"}}
            ]}
        }}}"#;
        let got = super::parse_issue_initiator(json, None, None).unwrap();
        assert_eq!(got.moved_into_state, None);
        assert_eq!(got.best().unwrap().email.as_deref(), Some("andrius@x.com"));
    }

    /// An unresolvable issue, an unassigned one, and a history that never
    /// reached the state must all degrade to "nobody" rather than erroring.
    #[test]
    fn initiator_degrades_when_there_is_nobody_to_credit() {
        let none =
            super::parse_issue_initiator(br#"{"data":{"issue":null}}"#, Some("s"), None).unwrap();
        assert_eq!(none.best(), None);

        let unassigned = super::parse_issue_initiator(
            br#"{"data":{"issue":{"assignee":null,"history":{"nodes":[]}}}}"#,
            Some("s-todo"),
            None,
        )
        .unwrap();
        assert_eq!(unassigned.best(), None);

        // History exists but never entered the watched column.
        let elsewhere = super::parse_issue_initiator(
            br#"{"data":{"issue":{"assignee":null,"history":{"nodes":[
                {"createdAt":"2026-09-09T09:00:00Z","toState":{"id":"s-other"},
                 "actor":{"id":"u-mark","name":"Mark","email":"mark@x.com"}}]}}}}"#,
            Some("s-todo"),
            None,
        )
        .unwrap();
        assert_eq!(elsewhere.best(), None);
    }

    /// Connection order is not documented as newest-first, so the newest
    /// arrival has to win regardless of the order Linear returned.
    #[test]
    fn initiator_takes_the_newest_arrival_whatever_order_it_arrives_in() {
        let json = br#"{"data":{"issue":{"assignee":null,"history":{"nodes":[
            {"createdAt":"2026-09-09T09:00:00Z","toState":{"id":"s-todo"},
             "actor":{"id":"u-new","name":"New","email":"new@x.com"}},
            {"createdAt":"2026-09-02T09:00:00Z","toState":{"id":"s-todo"},
             "actor":{"id":"u-old","name":"Old","email":"old@x.com"}}
        ]}}}}"#;
        let got = super::parse_issue_initiator(json, Some("s-todo"), None).unwrap();
        assert_eq!(got.best().unwrap().email.as_deref(), Some("new@x.com"));
    }

    #[test]
    fn a_teams_projects_are_listed_by_name() {
        let json = br#"{"data":{"team":{"projects":{"nodes":[
            {"id":"p2","name":"webshop"},{"id":"p1","name":"Backoffice"}]}}}}"#;
        let projects = parse_team_projects(json).unwrap();
        assert_eq!(
            projects.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["Backoffice", "webshop"]
        );
        assert!(parse_team_projects(br#"{"data":{"team":null}}"#)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn the_issue_context_reads_the_assignees_email() {
        let json = br#"{"data":{"issue":{"assignee":{"email":"ana@example.com"}}}}"#;
        assert_eq!(
            parse_issue_context(json).unwrap().assignee.as_deref(),
            Some("ana@example.com")
        );
        let none = br#"{"data":{"issue":{"assignee":null}}}"#;
        assert_eq!(parse_issue_context(none).unwrap().assignee, None);
    }

    #[test]
    fn an_assignee_is_an_email_or_none() {
        assert_eq!(Assignee::parse(" None "), Ok(Assignee::Nobody));
        assert_eq!(
            Assignee::parse("ana@example.com"),
            Ok(Assignee::Email("ana@example.com".into()))
        );
        assert!(Assignee::parse("").is_err());
        assert!(Assignee::parse("ana").unwrap_err().contains("not an email"));
    }

    #[test]
    fn the_user_lookup_matches_the_email_and_prefers_an_active_member() {
        let json = br#"{"data":{"users":{"nodes":[
            {"id":"u-old","email":"Ana@Example.com","active":false},
            {"id":"u-ana","email":"ana@example.com","active":true},
            {"id":"u-other","email":"anna@example.com","active":true}]}}}"#;
        let found = parse_user_by_email(json, "ANA@example.com")
            .unwrap()
            .unwrap();
        assert_eq!((found.id.as_str(), found.active), ("u-ana", true));
        let empty = br#"{"data":{"users":{"nodes":[]}}}"#;
        assert_eq!(parse_user_by_email(empty, "x@example.com").unwrap(), None);
    }

    /// A stand-in Linear holding one issue and three members, recording every
    /// assignee write.
    async fn fake_linear() -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<Option<String>>>>,
    ) {
        use std::sync::{Arc, Mutex};
        let writes: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
        let seen = writes.clone();
        let app = axum::Router::new().route(
            "/graphql",
            axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                let seen = seen.clone();
                async move {
                    let q = body["query"].as_str().unwrap_or_default();
                    let vars = &body["variables"];
                    let data = if q.contains("IssueLabels") {
                        if vars["id"] == "ECOM-12" {
                            serde_json::json!({ "issue": {
                                "id": "i-12", "identifier": "ECOM-12",
                                "team": { "id": "t-1" }, "labels": { "nodes": [] } } })
                        } else {
                            serde_json::json!({ "issue": null })
                        }
                    } else if q.contains("UsersByEmail") {
                        let users = [
                            ("u-ana", "ana@example.com", true),
                            ("u-bo", "bo@example.com", true),
                            ("u-gone", "gone@example.com", false),
                        ];
                        let wanted = vars["email"].as_str().unwrap_or_default();
                        let nodes: Vec<_> = users
                            .iter()
                            .filter(|(_, e, _)| e.eq_ignore_ascii_case(wanted))
                            .map(|(id, e, a)| serde_json::json!({ "id": id, "email": e, "active": a }))
                            .collect();
                        serde_json::json!({ "users": { "nodes": nodes } })
                    } else if q.contains("assigneeId") {
                        seen.lock()
                            .unwrap()
                            .push(vars["a"].as_str().map(str::to_string));
                        serde_json::json!({ "issueUpdate": { "success": true } })
                    } else {
                        serde_json::json!({})
                    };
                    axum::Json(serde_json::json!({ "data": data }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/graphql"), writes)
    }

    #[tokio::test]
    async fn an_issue_is_assigned_reassigned_and_cleared_and_a_bad_email_changes_nothing() {
        let (url, writes) = fake_linear().await;
        let c = LinearClient::new("k").with_endpoint(url);
        let email = |e: &str| Assignee::Email(e.into());

        let a = c
            .assign("ECOM-12", &email("ana@example.com"))
            .await
            .unwrap();
        assert_eq!(
            a,
            Assigned {
                issue: "ECOM-12".into(),
                assignee: Some("ana@example.com".into())
            }
        );
        let b = c.assign("ECOM-12", &email("BO@example.com")).await.unwrap();
        assert_eq!(b.assignee.as_deref(), Some("bo@example.com"));
        let cleared = c.assign("ECOM-12", &Assignee::Nobody).await.unwrap();
        assert_eq!(cleared.assignee, None);
        assert_eq!(
            *writes.lock().unwrap(),
            vec![Some("u-ana".to_string()), Some("u-bo".to_string()), None]
        );

        // Refused before any write.
        let unknown = c
            .assign("ECOM-12", &email("who@example.com"))
            .await
            .unwrap_err();
        assert!(matches!(unknown, AssignError::UnknownUser(_)));
        assert!(unknown.to_string().contains("nothing was changed"));
        let gone = c
            .assign("ECOM-12", &email("gone@example.com"))
            .await
            .unwrap_err();
        assert!(matches!(gone, AssignError::Deactivated(_)));
        let no_issue = c
            .assign("ECOM-99", &email("ana@example.com"))
            .await
            .unwrap_err();
        assert!(matches!(no_issue, AssignError::Issue(_)));
        assert_eq!(writes.lock().unwrap().len(), 3, "no write after a refusal");
    }

    #[test]
    fn parse_issue_context_reads_team_state_and_delegate() {
        let json = br#"{"data":{"issue":{
            "team":{"id":"team-1"},
            "project":{"id":"proj-1"},
            "state":{"id":"state-1","name":"To Do"},
            "delegate":{"id":"app-user-1"}}}}"#;
        let ctx = parse_issue_context(json).unwrap();
        assert_eq!(ctx.team_id.as_deref(), Some("team-1"));
        assert_eq!(ctx.project_id.as_deref(), Some("proj-1"));
        assert_eq!(ctx.state_id.as_deref(), Some("state-1"));
        assert_eq!(ctx.state_name.as_deref(), Some("To Do"));
        assert_eq!(ctx.delegate_id.as_deref(), Some("app-user-1"));
    }

    #[test]
    fn a_sub_issue_names_the_epic_above_it() {
        // The supervisor fires on a piece and has to reach its epic; every
        // other read in this client goes downward.
        let ctx = parse_issue_context(
            br#"{"data":{"issue":{
                 "team":{"id":"t1"},"state":{"id":"s1","name":"Built"},
                 "parent":{"id":"epic-9"},
                 "labels":{"nodes":[{"name":"corrective"},{"name":"AI Eligible"}]}}}}"#,
        )
        .unwrap();
        assert_eq!(ctx.parent_id.as_deref(), Some("epic-9"));
        assert_eq!(ctx.labels, ["corrective", "AI Eligible"]);
        assert_eq!(ctx.state_name.as_deref(), Some("Built"));
    }

    #[test]
    fn a_top_level_issue_has_no_parent_and_that_is_not_an_error() {
        // An epic itself, or any issue filed on its own. The supervisor uses
        // the absence to tell "this is not a piece of anything" from a read
        // that failed.
        let ctx = parse_issue_context(
            br#"{"data":{"issue":{"team":{"id":"t1"},"state":{"id":"s1","name":"Todo"}}}}"#,
        )
        .unwrap();
        assert!(ctx.parent_id.is_none());
        assert!(ctx.labels.is_empty());
    }

    #[test]
    fn parse_issue_context_degrades_on_missing_pieces() {
        // Not delegated to anyone — `delegate` is null until an agent is assigned.
        let json = br#"{"data":{"issue":{"team":{"id":"t"},
            "state":{"id":"s","name":"Backlog"},"delegate":null}}}"#;
        let ctx = parse_issue_context(json).unwrap();
        assert_eq!(ctx.delegate_id, None);
        assert_eq!(ctx.state_name.as_deref(), Some("Backlog"));
        // An unresolvable id gives an empty context, not an error.
        assert_eq!(
            parse_issue_context(br#"{"data":{"issue":null}}"#).unwrap(),
            IssueContext::default()
        );
        assert!(parse_issue_context(br#"{"errors":[{"message":"no"}]}"#).is_err());
    }

    #[test]
    fn parse_issue_relations_splits_blockers_by_direction() {
        // ECOM-898 holds "blocks ECOM-900"; ECOM-896 and ECOM-897 each hold
        // "blocks ECOM-898", so they arrive as inverse relations. The related
        // and duplicate links are not blocking and are dropped.
        let json = br#"{"data":{"issue":{
            "relations":{"nodes":[
                {"type":"blocks","relatedIssue":{"identifier":"ECOM-900","title":"Later",
                    "state":{"name":"Backlog","type":"backlog"}}},
                {"type":"related","relatedIssue":{"identifier":"ECOM-1","title":"x",
                    "state":{"name":"Todo","type":"unstarted"}}}
            ]},
            "inverseRelations":{"nodes":[
                {"type":"blocks","issue":{"identifier":"ECOM-896","title":"First",
                    "state":{"name":"In Progress","type":"started"}}},
                {"type":"blocks","issue":{"identifier":"ECOM-897","title":"Second",
                    "state":{"name":"Done","type":"completed"}}},
                {"type":"duplicate","issue":{"identifier":"ECOM-2","title":"y",
                    "state":{"name":"Canceled","type":"canceled"}}}
            ]}
        }}}"#;
        let r = parse_issue_relations(json).unwrap();
        let ids = |v: &[RelatedIssue]| v.iter().map(|i| i.identifier.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&r.blocked_by), ["ECOM-896", "ECOM-897"]);
        assert_eq!(ids(&r.blocks), ["ECOM-900"]);
        assert_eq!(r.blocked_by[0].state_name.as_deref(), Some("In Progress"));
        assert_eq!(r.blocked_by[1].state_type.as_deref(), Some("completed"));
        assert_eq!(r.blocked_by[0].title.as_deref(), Some("First"));
    }

    #[test]
    fn parse_issue_relations_prints_empty_lists_when_there_are_none() {
        let json =
            br#"{"data":{"issue":{"relations":{"nodes":[]},"inverseRelations":{"nodes":[]}}}}"#;
        let r = parse_issue_relations(json).unwrap();
        assert_eq!(r, IssueRelations::default());
        assert_eq!(
            serde_json::to_value(&r).unwrap(),
            serde_json::json!({ "blocked_by": [], "blocks": [] })
        );
        assert_eq!(
            parse_issue_relations(br#"{"data":{"issue":null}}"#).unwrap(),
            IssueRelations::default()
        );
        assert!(parse_issue_relations(br#"{"errors":[{"message":"no"}]}"#).is_err());
    }

    #[test]
    fn preview_query_gates_on_delegation_and_status() {
        // Regression guard for the two gates. `delegate` replaced the old
        // eligibility label; dropping it would make the poller claim anything in
        // the column, and dropping `state` would ignore the configured trigger.
        assert!(
            ISSUES_QUERY.contains("delegate: { id: { eq: $delegateId } }"),
            "the poller must only claim issues delegated to the app"
        );
        assert!(
            ISSUES_QUERY.contains("state: { id: { eq: $stateId } }"),
            "the poller must only claim issues in the binding's source status"
        );
        assert!(ISSUES_QUERY.contains("$delegateId: ID!"));
    }

    #[test]
    fn parse_app_user_id_reads_viewer() {
        let json = br#"{"data":{"viewer":{"id":"app-user-1"}}}"#;
        assert_eq!(parse_app_user_id(json).unwrap(), "app-user-1");
        assert!(parse_app_user_id(br#"{"errors":[{"message":"nope"}]}"#).is_err());
    }

    #[test]
    fn parse_viewer_reads_the_person() {
        let p = parse_viewer(
            br#"{"data":{"viewer":{"id":"u-1","name":"Mark","email":"mnl@work.test"}}}"#,
        )
        .unwrap();
        assert_eq!(p.id.as_deref(), Some("u-1"));
        assert_eq!(p.email.as_deref(), Some("mnl@work.test"));
        assert!(parse_viewer(br#"{"data":{"viewer":{"id":""}}}"#).is_err());
        assert!(parse_viewer(br#"{"errors":[{"message":"nope"}]}"#).is_err());
    }

    #[test]
    fn label_trigger_filter_wants_the_label_and_no_delegate() {
        let f = label_trigger_filter("t-1", "s-todo", " harness:ready ", None);
        assert_eq!(
            f,
            serde_json::json!({
                "team": { "id": { "eq": "t-1" } },
                "state": { "id": { "eq": "s-todo" } },
                "delegate": { "null": true },
                "labels": { "some": { "name": { "eqIgnoreCase": "harness:ready" } } },
            })
        );
        let in_project = label_trigger_filter("t-1", "s-todo", "x", Some("p-1"));
        assert_eq!(
            in_project["project"],
            serde_json::json!({ "id": { "eq": "p-1" } })
        );
        assert!(LABELLED_ISSUES_QUERY.contains("$filter: IssueFilter!"));
    }

    #[test]
    fn label_patterns_match_names_groups_and_prefixes() {
        assert!(label_matches("harness:ready", "Harness:Ready", None));
        assert!(!label_matches("harness:ready", "harness:skip", None));
        assert!(label_matches("wayfinder:*", "wayfinder:blocked", None));
        assert!(!label_matches("wayfinder:*", "wayfinding", None));
        // A group's name stands for every label in it.
        assert!(label_matches("harness", "ready", Some("Harness")));
        assert!(label_matches("harness*", "ready", Some("harness")));
        assert!(!label_matches("  ", "anything", None));
    }

    #[test]
    fn issue_query_filters_in_linear_and_on_labels() {
        let q = IssueQuery {
            team_id: "t-1".into(),
            state_id: Some("s-todo".into()),
            assignee: AssigneeFilter::Unassigned,
            with_labels: vec![],
            without_labels: vec!["wayfinder:*".into(), "harness:*".into()],
            cycle: CycleFilter::Any,
            limit: 5,
        };
        assert_eq!(
            q.filter(),
            serde_json::json!({
                "team": { "id": { "eq": "t-1" } },
                "state": { "id": { "eq": "s-todo" } },
                "assignee": { "null": true },
            })
        );
        let issue = |labels: &[&str]| TeamIssue {
            id: "i".into(),
            identifier: "ECOM-1".into(),
            title: "t".into(),
            description: String::new(),
            url: None,
            state: None,
            assignee: None,
            labels: labels.iter().map(|l| l.to_string()).collect(),
            label_groups: vec![None; labels.len()],
            created_at: None,
            priority: 0,
            cycle: None,
        };
        assert!(q.keeps(&issue(&[])));
        assert!(q.keeps(&issue(&["bug"])));
        assert!(!q.keeps(&issue(&["bug", "harness:ready"])));
        assert!(!q.keeps(&issue(&["wayfinder:later"])));

        let only_bugs = IssueQuery {
            with_labels: vec!["bug".into()],
            ..q.clone()
        };
        assert!(only_bugs.keeps(&issue(&["Bug"])));
        assert!(!only_bugs.keeps(&issue(&[])));

        let mine = IssueQuery {
            assignee: AssigneeFilter::Email("a@x.test".into()),
            ..q
        };
        assert_eq!(
            mine.filter()["assignee"],
            serde_json::json!({ "email": { "eqIgnoreCase": "a@x.test" } })
        );
    }

    #[test]
    fn a_listing_narrows_by_cycle_in_linear() {
        let q = |cycle| {
            IssueQuery {
                team_id: "t-1".into(),
                cycle,
                limit: 5,
                ..IssueQuery::default()
            }
            .filter()
        };
        assert!(q(CycleFilter::Any).get("cycle").is_none());
        assert_eq!(
            q(CycleFilter::None)["cycle"],
            serde_json::json!({ "null": true })
        );
        assert_eq!(
            q(CycleFilter::In(CycleRef::Current))["cycle"],
            serde_json::json!({ "isActive": { "eq": true } })
        );
        assert_eq!(
            q(CycleFilter::In(CycleRef::Next))["cycle"],
            serde_json::json!({ "isNext": { "eq": true } })
        );
        assert_eq!(
            q(CycleFilter::In(CycleRef::Number(42)))["cycle"],
            serde_json::json!({ "number": { "eq": 42 } })
        );
    }

    #[test]
    fn a_cycle_is_named_current_next_or_by_number() {
        assert_eq!(CycleRef::parse("next"), Some(CycleRef::Next));
        assert_eq!(CycleRef::parse(" Current "), Some(CycleRef::Current));
        assert_eq!(CycleRef::parse("42"), Some(CycleRef::Number(42)));
        // `none` is not a cycle: the caller decides what it means.
        assert_eq!(CycleRef::parse("none"), None);
        assert_eq!(CycleRef::parse("-1"), None);
        assert_eq!(CycleRef::parse("upcoming"), None);
    }

    #[test]
    fn a_cycle_is_looked_up_in_the_issues_own_team() {
        // Two teams both have a "next" cycle; the wrong one is a valid id that
        // Linear refuses on an issue of the other team.
        assert_eq!(
            cycle_filter("t-ecom", CycleRef::Next),
            serde_json::json!({
                "isNext": { "eq": true },
                "team": { "id": { "eq": "t-ecom" } },
            })
        );
        let cycles = parse_cycles(
            br#"{"data":{"cycles":{"nodes":[
                {"id":"c-43","number":43.0,"startsAt":"2026-11-24T00:00:00.000Z","endsAt":"2026-12-08T00:00:00.000Z"}]}}}"#,
        )
        .unwrap();
        assert_eq!(
            cycles,
            vec![Cycle {
                id: "c-43".into(),
                number: 43,
                starts_at: Some("2026-11-24T00:00:00.000Z".into()),
                ends_at: Some("2026-12-08T00:00:00.000Z".into()),
            }]
        );
        assert!(parse_cycles(br#"{"data":{"cycles":{"nodes":[]}}}"#)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn a_move_sets_the_cycle_only_when_asked() {
        // No key leaves the cycle alone; a null key takes the issue out of it.
        assert_eq!(
            move_input("s-1", None),
            serde_json::json!({ "stateId": "s-1" })
        );
        assert_eq!(
            move_input("s-1", Some(None)),
            serde_json::json!({ "stateId": "s-1", "cycleId": null })
        );
        assert_eq!(
            move_input("s-1", Some(Some("c-43"))),
            serde_json::json!({ "stateId": "s-1", "cycleId": "c-43" })
        );
    }

    #[test]
    fn an_update_sends_only_the_fields_it_was_given() {
        // Every other field of the issue -- title, status, labels, assignee --
        // is absent from the input, which is what leaves it as it was.
        assert_eq!(
            update_input(Some("## Problem"), None),
            serde_json::json!({ "description": "## Problem" })
        );
        assert_eq!(
            update_input(None, Some(Some("c-43"))),
            serde_json::json!({ "cycleId": "c-43" })
        );
        assert_eq!(
            update_input(Some("x"), Some(None)),
            serde_json::json!({ "description": "x", "cycleId": null })
        );
    }

    #[test]
    fn an_issue_prints_its_cycle_or_null() {
        let ctx = parse_issue_context(
            br#"{"data":{"issue":{"team":{"id":"t1"},"state":{"id":"s1","name":"Todo"},
                 "cycle":{"id":"c-42","number":42,"startsAt":"2026-11-10T00:00:00.000Z","endsAt":"2026-11-24T00:00:00.000Z"}}}}"#,
        )
        .unwrap();
        let printed = serde_json::to_value(&ctx).unwrap();
        // The id is for writing, not for a step to read.
        assert_eq!(
            printed["cycle"],
            serde_json::json!({
                "number": 42,
                "starts_at": "2026-11-10T00:00:00.000Z",
                "ends_at": "2026-11-24T00:00:00.000Z",
            })
        );
        let none = parse_issue_context(
            br#"{"data":{"issue":{"team":{"id":"t1"},"state":{"id":"s1","name":"Backlog"},"cycle":null}}}"#,
        )
        .unwrap();
        assert!(serde_json::to_value(&none).unwrap()["cycle"].is_null());
        assert!(ISSUE_CONTEXT_QUERY.contains("cycle {"));
        assert!(TEAM_ISSUES_QUERY.contains("cycle {"));
    }

    #[test]
    fn parse_team_issues_reads_a_page_and_its_cursor() {
        let json = br#"{"data":{"issues":{
            "nodes":[{"id":"i-1","identifier":"ECOM-7","title":"Fix it","description":"Body",
              "url":"https://linear.app/x/issue/ECOM-7","createdAt":"2026-11-01T00:00:00Z",
              "priority":2,"state":{"name":"Todo"},"assignee":null,
              "labels":{"nodes":[{"name":"bug","parent":null},{"name":"ready","parent":{"name":"harness"}}]}},
             {"id":"i-2","identifier":"ECOM-8","title":"No priority"}],
            "pageInfo":{"hasNextPage":true,"endCursor":"c-1"}}}}"#;
        let (issues, next) = parse_team_issues(json).unwrap();
        assert_eq!(next.as_deref(), Some("c-1"));
        assert_eq!(issues[0].identifier, "ECOM-7");
        assert_eq!(issues[0].labels, vec!["bug", "ready"]);
        assert_eq!(issues[0].label_groups, vec![None, Some("harness".into())]);
        assert_eq!(issues[0].state.as_deref(), Some("Todo"));
        assert_eq!(issues[0].priority, 2);
        // An issue without one reads as 0, Linear's "no priority".
        assert_eq!(issues[1].priority, 0);
        // The group list is for filtering, not for printing; the priority is.
        let printed = serde_json::to_value(&issues[0]).unwrap();
        assert!(printed.get("label_groups").is_none());
        assert_eq!(printed["priority"], 2);

        let last = br#"{"data":{"issues":{"nodes":[],"pageInfo":{"hasNextPage":false,"endCursor":"c-9"}}}}"#;
        assert_eq!(parse_team_issues(last).unwrap().1, None);
    }

    #[test]
    fn pick_label_prefers_the_team_and_never_a_group() {
        let json = br#"{"data":{"issueLabels":{"nodes":[
            {"id":"grp","name":"harness:ready","isGroup":true,"team":null},
            {"id":"ws","name":"harness:ready","isGroup":false,"team":null},
            {"id":"other","name":"harness:ready","isGroup":false,"team":{"id":"t-2"}},
            {"id":"own","name":"harness:ready","isGroup":false,"team":{"id":"t-1"}}]}}}"#;
        assert_eq!(
            pick_label(json, Some("t-1")).unwrap().as_deref(),
            Some("own")
        );
        assert_eq!(
            pick_label(json, Some("t-3")).unwrap().as_deref(),
            Some("ws")
        );
        let none = br#"{"data":{"issueLabels":{"nodes":[]}}}"#;
        assert_eq!(pick_label(none, Some("t-1")).unwrap(), None);
    }

    #[test]
    fn parse_issue_labels_reads_team_and_labels() {
        let json = br#"{"data":{"issue":{"id":"i-1","identifier":"ECOM-7","team":{"id":"t-1"},
            "labels":{"nodes":[{"id":"l-1","name":"bug"}]}}}}"#;
        let got = parse_issue_labels(json).unwrap();
        assert_eq!(got.team_id.as_deref(), Some("t-1"));
        assert_eq!(got.labels, vec![("l-1".to_string(), "bug".to_string())]);
        assert!(parse_issue_labels(br#"{"data":{"issue":null}}"#).is_err());
    }

    #[test]
    fn agent_activity_mutation_success_parsing() {
        assert!(expect_mutation_success(
            br#"{"data":{"agentActivityCreate":{"success":true}}}"#,
            "agentActivityCreate"
        )
        .is_ok());
        assert!(expect_mutation_success(
            br#"{"data":{"agentActivityCreate":{"success":false}}}"#,
            "agentActivityCreate"
        )
        .is_err());
    }

    #[test]
    fn extract_upload_urls_finds_images_links_and_bare_urls() {
        let md = "Repro below.\n\n\
            ![shot](https://uploads.linear.app/a/b/c)\n\
            Also [the log](https://uploads.linear.app/d/e/f) and bare \
            https://uploads.linear.app/g/h/i here.\n";
        assert_eq!(
            extract_upload_urls(md),
            vec![
                "https://uploads.linear.app/a/b/c",
                "https://uploads.linear.app/d/e/f",
                "https://uploads.linear.app/g/h/i",
            ]
        );
    }

    #[test]
    fn extract_upload_urls_ignores_other_hosts_and_dedupes() {
        // Only the uploads host is ever collected — the markdown is user-authored,
        // so treating any URL in it as fetchable would be an SSRF hole.
        let md = "![a](https://evil.example.com/x.png) \
                  ![b](https://linear.app/acme/issue/COR-1) \
                  ![c](https://uploads.linear.app/keep/me) \
                  ![c again](https://uploads.linear.app/keep/me)";
        assert_eq!(
            extract_upload_urls(md),
            vec!["https://uploads.linear.app/keep/me"]
        );
        // A bare host with no path isn't a file.
        assert!(extract_upload_urls("https://uploads.linear.app/").is_empty());
        assert!(extract_upload_urls("no links here").is_empty());
    }

    #[test]
    fn extract_upload_urls_trims_trailing_punctuation() {
        // Upload paths are UUID segments, so nothing legitimate ends in these.
        for (md, want) in [
            (
                "see https://uploads.linear.app/a/b.",
                "https://uploads.linear.app/a/b",
            ),
            (
                "see https://uploads.linear.app/a/b, then",
                "https://uploads.linear.app/a/b",
            ),
            (
                "<https://uploads.linear.app/a/b>",
                "https://uploads.linear.app/a/b",
            ),
        ] {
            assert_eq!(extract_upload_urls(md), vec![want.to_string()], "for {md}");
        }
    }

    #[test]
    fn upload_extension_allowlists_model_safe_image_types() {
        let up = |ct: &str| Upload {
            bytes: vec![],
            content_type: ct.to_string(),
        };
        assert_eq!(up("image/png").extension(), Some("png"));
        assert_eq!(up("image/jpeg").extension(), Some("jpg"));
        assert_eq!(up("image/gif").extension(), Some("gif"));
        assert_eq!(up("image/webp").extension(), Some("webp"));
        // Charset parameters are tolerated.
        assert_eq!(up("image/png; charset=binary").extension(), Some("png"));
        // SVG can carry script; PDFs and everything else are not images we pass on.
        assert_eq!(up("image/svg+xml").extension(), None);
        assert_eq!(up("application/pdf").extension(), None);
        assert_eq!(up("").extension(), None);
    }

    #[test]
    fn parse_created_session_reads_the_id() {
        let json = br#"{"data":{"agentSessionCreateOnIssue":{"success":true,
            "agentSession":{"id":"sess-abc"}}}}"#;
        assert_eq!(parse_created_session(json).unwrap(), "sess-abc");
    }

    #[test]
    fn parse_created_session_rejects_failure_and_missing_session() {
        assert!(parse_created_session(
            br#"{"data":{"agentSessionCreateOnIssue":{"success":false,"agentSession":null}}}"#
        )
        .is_err());
        assert!(parse_created_session(
            br#"{"data":{"agentSessionCreateOnIssue":{"success":true,"agentSession":null}}}"#
        )
        .is_err());
        // A GraphQL error — e.g. a credential without the agent scopes — surfaces
        // rather than being read as a session id.
        let err =
            parse_created_session(br#"{"errors":[{"message":"not authorized"}]}"#).unwrap_err();
        assert!(err.0.contains("not authorized"));
    }

    /// `agentSessionCreate` is `[Internal]` in Linear's schema and answers a
    /// third-party app with `Access denied`, which cost a deploy to discover.
    /// `agentSessionCreateOnIssue` is the public mutation; keep it that way.
    #[test]
    fn session_create_uses_the_public_mutation_not_the_internal_one() {
        assert!(AGENT_SESSION_CREATE_MUTATION.contains("agentSessionCreateOnIssue(input:"));
        assert!(AGENT_SESSION_CREATE_MUTATION.contains("$input: AgentSessionCreateOnIssue!"));
        assert!(AGENT_SESSION_CREATE_MUTATION.contains("agentSession { id }"));
        // The internal variant's input type must not creep back in — its
        // `appUserId` is the privilege Linear withholds.
        assert!(!AGENT_SESSION_CREATE_MUTATION.contains("AgentSessionCreateInput"));
        assert!(!AGENT_SESSION_CREATE_MUTATION.contains("appUserId"));
    }

    /// A personal key would open a session belonging to the human who minted it,
    /// so the client refuses before spending a round-trip.
    #[test]
    fn only_an_app_actor_can_open_a_session() {
        assert!(session_auth_check(&LinearAuth::OauthToken("tok".into())).is_ok());
        let err = session_auth_check(&LinearAuth::PersonalKey("lin_api_x".into())).unwrap_err();
        assert!(err.0.contains("app (OAuth)"), "{}", err.0);
    }

    #[test]
    fn parse_organization_maps_workspace() {
        let json = br#"{"data":{"organization":{"id":"org1","name":"Acme","urlKey":"acme"}}}"#;
        let w = parse_organization(json).unwrap();
        assert_eq!(w.id, "org1");
        assert_eq!(w.name, "Acme");
        assert_eq!(w.url_key, "acme");
    }

    #[test]
    fn parse_organization_surfaces_graphql_errors() {
        let json = br#"{"errors":[{"message":"Authentication required, not authenticated"}]}"#;
        let err = parse_organization(json).unwrap_err();
        assert!(err.0.contains("not authenticated"));
    }

    #[test]
    fn mutation_success_parsing() {
        assert!(expect_mutation_success(
            br#"{"data":{"issueUpdate":{"success":true}}}"#,
            "issueUpdate"
        )
        .is_ok());
        assert!(expect_mutation_success(
            br#"{"data":{"attachmentCreate":{"success":true}}}"#,
            "attachmentCreate"
        )
        .is_ok());
        assert!(expect_mutation_success(
            br#"{"data":{"issueUpdate":{"success":false}}}"#,
            "issueUpdate"
        )
        .is_err());
        assert!(expect_mutation_success(
            br#"{"data":{"attachmentCreate":{"success":false}}}"#,
            "attachmentCreate"
        )
        .is_err());
        // A GraphQL error surfaces through gql_data.
        assert!(expect_mutation_success(
            br#"{"errors":[{"message":"not authorized"}]}"#,
            "issueUpdate"
        )
        .is_err());
    }

    #[test]
    fn create_issue_parses_payload() {
        let json = br#"{"data":{"issueCreate":{"success":true,"issue":{
            "id":"i1","identifier":"COR-42",
            "url":"https://linear.app/acme/issue/COR-42"}}}}"#;
        let c = parse_created_issue(json).unwrap();
        assert_eq!(c.id, "i1");
        assert_eq!(c.identifier, "COR-42");
        assert_eq!(c.url, "https://linear.app/acme/issue/COR-42");
    }

    #[test]
    fn create_issue_rejects_unsuccessful_or_errored() {
        // success:false → error.
        assert!(
            parse_created_issue(br#"{"data":{"issueCreate":{"success":false,"issue":null}}}"#)
                .is_err()
        );
        // success but no issue → error.
        assert!(
            parse_created_issue(br#"{"data":{"issueCreate":{"success":true,"issue":null}}}"#)
                .is_err()
        );
        // GraphQL error surfaces through gql_data.
        assert!(parse_created_issue(br#"{"errors":[{"message":"team not found"}]}"#).is_err());
    }

    #[test]
    fn parse_discovery_maps_teams_states_labels() {
        let json = br#"{"data":{"teams":{"nodes":[
            {"id":"t1","name":"Core","key":"COR",
             "states":{"nodes":[
                {"id":"s1","name":"To Do","type":"unstarted","position":1.0},
                {"id":"s2","name":"In Progress","type":"started","position":2.0}]},
             "labels":{"nodes":[{"id":"l1","name":"bug"}]}}
        ]}}}"#;
        let d = parse_discovery(json).unwrap();
        assert_eq!(d.teams.len(), 1);
        let t = &d.teams[0];
        assert_eq!(t.key, "COR");
        assert_eq!(t.states.len(), 2);
        assert_eq!(t.states[1].kind, "started");
        assert_eq!(t.labels[0].name, "bug");
    }

    #[test]
    fn parse_discovery_surfaces_graphql_errors() {
        let json = br#"{"errors":[{"message":"authentication required"}]}"#;
        let err = parse_discovery(json).unwrap_err();
        assert!(err.0.contains("authentication required"));
    }

    #[test]
    fn discovery_query_stays_under_linear_complexity_cap() {
        // Regression guard: Linear caps complexity at 10k (charged on requested
        // page sizes). `teams(first: 250)` blew it at ~32.8k in production.
        assert!(
            DISCOVERY_QUERY.contains("teams(first: 50)"),
            "cap teams at 50 to stay under Linear's 10k complexity limit"
        );
        assert!(
            !DISCOVERY_QUERY.contains("first: 250"),
            "teams(first: 250) exceeds Linear's complexity cap"
        );
    }

    #[test]
    fn error_detail_extracts_graphql_messages() {
        // Linear returns this shape even on HTTP 400 (e.g. a bad API key).
        let body = br#"{"errors":[{"message":"Authentication required, not authenticated"}]}"#;
        assert_eq!(
            error_detail(body),
            "Authentication required, not authenticated"
        );
    }

    #[test]
    fn error_detail_falls_back_to_truncated_raw_body() {
        assert_eq!(error_detail(b""), "(empty response body)");
        assert_eq!(error_detail(b"  Bad Request  "), "Bad Request");
        let long = vec![b'x'; 500];
        assert_eq!(error_detail(&long).len(), 300);
    }

    #[test]
    fn parse_issues_returns_every_issue_with_its_labels() {
        // No eligibility gate any more — every issue in the column comes back,
        // but labels are still carried so the failed-label lifecycle can filter.
        let json = br#"{"data":{"issues":{"nodes":[
            {"id":"i1","identifier":"COR-1","title":"One","url":"u1",
             "labels":{"nodes":[{"name":"ai-failed"}]}},
            {"id":"i2","identifier":"COR-2","title":"Two","url":"u2",
             "labels":{"nodes":[{"name":"bug"}]}}
        ]}}}"#;
        let all = parse_issues(json).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].labels, vec!["ai-failed".to_string()]);
    }

    #[test]
    fn parse_issues_handles_missing_labels() {
        let json = br#"{"data":{"issues":{"nodes":[
            {"id":"i1","identifier":"COR-3","title":"No labels field","url":"u3"}
        ]}}}"#;
        let issues = parse_issues(json).unwrap();
        assert_eq!(issues.len(), 1);
        assert!(issues[0].labels.is_empty());
    }
    fn children(raw: &str) -> Vec<SubIssue> {
        parse_children(
            format!(r#"{{"data":{{"issue":{{"children":{{"nodes":{raw}}}}}}}}}"#).as_bytes(),
        )
        .expect("parse")
    }

    #[test]
    fn children_come_back_in_board_order_not_response_order() {
        // The orchestrator builds them one at a time, so "which is next" is the
        // whole question — and Linear returns children in creation order.
        let list = children(
            r#"[
              {"id":"c","identifier":"AIH-3","title":"Third","url":"u3","sortOrder":3.5,
               "state":{"id":"s1","name":"Queued"},"labels":{"nodes":[]}},
              {"id":"a","identifier":"AIH-1","title":"First","url":"u1","sortOrder":1.0,
               "state":{"id":"s2","name":"Done"},"labels":{"nodes":[]}},
              {"id":"b","identifier":"AIH-2","title":"Second","url":"u2","sortOrder":2.25,
               "state":{"id":"s1","name":"Queued"},"labels":{"nodes":[]}}
            ]"#,
        );
        assert_eq!(
            list.iter()
                .map(|c| c.identifier.as_str())
                .collect::<Vec<_>>(),
            ["AIH-1", "AIH-2", "AIH-3"]
        );
        // The next piece to build is the first one not yet finished.
        let next = list.iter().find(|c| c.state == "Queued").unwrap();
        assert_eq!(next.identifier, "AIH-2");
    }

    #[test]
    fn pieces_build_in_the_epics_own_sub_issue_order_not_the_boards() {
        // Written 1, 2, 3, so Linear gave the newest the lowest board order:
        // by `sortOrder` the epic would build 3/3 first. The sub-issue list on
        // the epic still reads 1, 2, 3, and that is what a person checks.
        let list = children(
            r#"[
              {"id":"a","identifier":"N-1","title":"1/3","url":"u","sortOrder":-1.0,
               "subIssueSortOrder":1.0,"state":{"id":"s","name":"Todo"},"labels":{"nodes":[]}},
              {"id":"b","identifier":"N-2","title":"2/3","url":"u","sortOrder":-2.0,
               "subIssueSortOrder":2.0,"state":{"id":"s","name":"Todo"},"labels":{"nodes":[]}},
              {"id":"c","identifier":"N-3","title":"3/3","url":"u","sortOrder":-3.0,
               "subIssueSortOrder":3.0,"state":{"id":"s","name":"Todo"},"labels":{"nodes":[]}}
            ]"#,
        );
        assert_eq!(
            list.iter()
                .map(|c| c.identifier.as_str())
                .collect::<Vec<_>>(),
            ["N-1", "N-2", "N-3"]
        );
    }

    #[test]
    fn without_a_sub_issue_order_for_every_piece_the_board_order_decides() {
        // The two scales do not mix: one piece missing its list position puts
        // every piece back on board order rather than interleaving the two.
        let list = children(
            r#"[
              {"id":"a","identifier":"N-1","title":"a","url":"u","sortOrder":2.0,
               "subIssueSortOrder":-50.0,"state":{"id":"s","name":"Todo"},"labels":{"nodes":[]}},
              {"id":"b","identifier":"N-2","title":"b","url":"u","sortOrder":1.0,
               "state":{"id":"s","name":"Todo"},"labels":{"nodes":[]}}
            ]"#,
        );
        assert_eq!(
            list.iter()
                .map(|c| c.identifier.as_str())
                .collect::<Vec<_>>(),
            ["N-2", "N-1"]
        );
    }

    #[test]
    fn a_child_carries_when_it_finished() {
        // The order pieces were *built* in, which `sortOrder` stops describing:
        // Linear reassigns it as cards move between columns, so by the time an
        // epic finishes it says where the cards ended up. The first real epic's
        // pull request listed its three pieces in exactly reverse order.
        let list = children(
            r#"[
              {"id":"a","identifier":"A-1","title":"first","url":"u","sortOrder":3.0,
               "completedAt":"2026-08-30T13:12:42.471Z",
               "state":{"id":"s1","name":"Done","type":"completed"},"labels":{"nodes":[]}},
              {"id":"b","identifier":"A-2","title":"still going","url":"u","sortOrder":1.0,
               "state":{"id":"s2","name":"In Progress","type":"started"},"labels":{"nodes":[]}}
            ]"#,
        );
        let by_id = |id: &str| list.iter().find(|c| c.identifier == id).unwrap();
        assert_eq!(
            by_id("A-1").completed_at.as_deref(),
            Some("2026-08-30T13:12:42.471Z")
        );
        // Absent, not an error: a piece that has not finished has no time.
        assert!(by_id("A-2").completed_at.is_none());
    }

    #[test]
    fn a_child_says_whether_it_has_begun() {
        // "Which piece starts next" has to be answerable without knowing what
        // this workspace calls its columns. Linear's own category is what makes
        // that possible: a name is whatever somebody typed.
        let list = children(
            r#"[
              {"id":"a","identifier":"A-1","title":"done","url":"u","sortOrder":1.0,
               "state":{"id":"s1","name":"Done","type":"completed"},"labels":{"nodes":[]}},
              {"id":"b","identifier":"A-2","title":"building","url":"u","sortOrder":2.0,
               "state":{"id":"s2","name":"In Progress","type":"started"},"labels":{"nodes":[]}},
              {"id":"c","identifier":"A-3","title":"waiting","url":"u","sortOrder":3.0,
               "state":{"id":"s3","name":"Backlog","type":"backlog"},"labels":{"nodes":[]}}
            ]"#,
        );
        assert_eq!(
            list.iter()
                .map(|c| c.state_type.as_str())
                .collect::<Vec<_>>(),
            ["completed", "started", "backlog"]
        );
        // The next piece to begin is the first that has not.
        let next = list
            .iter()
            .find(|c| matches!(c.state_type.as_str(), "backlog" | "unstarted"));
        assert_eq!(next.unwrap().identifier, "A-3");
    }

    #[test]
    fn a_child_carries_what_the_supervisor_grades_against() {
        let list = children(
            r#"[{"id":"x","identifier":"AIH-9","title":"Add the thing",
                 "url":"https://l/x","sortOrder":1.0,
                 "description":"Acceptance:\n- it works",
                 "state":{"id":"st","name":"Built"},
                 "labels":{"nodes":[{"name":"corrective"},{"name":"AI Eligible"}]}}]"#,
        );
        let c = &list[0];
        assert_eq!(c.id, "x");
        assert_eq!(c.state_id, "st");
        assert_eq!(c.state, "Built");
        assert_eq!(c.body.as_deref(), Some("Acceptance:\n- it works"));
        assert_eq!(c.labels, ["corrective", "AI Eligible"]);
    }

    #[test]
    fn an_epic_with_no_children_is_empty_not_an_error() {
        assert!(children("[]").is_empty());
        // And an id that resolves to nothing at all.
        assert!(parse_children(br#"{"data":{"issue":null}}"#)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn one_malformed_child_does_not_fail_the_epic_read() {
        // A missing state or label set must not cost the caller every other
        // sub-issue: the orchestrator would lose its entire memory of the epic.
        let list = children(
            r#"[{"id":"y","identifier":"AIH-4","title":"Odd one","url":"u","sortOrder":1.0}]"#,
        );
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].state, "unknown");
        assert!(list[0].state_id.is_empty());
        assert!(list[0].labels.is_empty());
        assert!(list[0].body.is_none());
    }

    #[test]
    fn an_empty_description_reads_as_absent() {
        // "no acceptance criteria" and "whitespace" must not be different cases
        // to the supervisor.
        let list = children(
            r#"[{"id":"z","identifier":"AIH-5","title":"T","url":"u","sortOrder":1.0,
                 "description":"   ","state":{"id":"s","name":"Queued"},
                 "labels":{"nodes":[]}}]"#,
        );
        assert!(list[0].body.is_none());
    }

    #[test]
    fn parse_comments_maps_body_author_and_time() {
        let json = br#"{"data":{"issue":{"comments":{"nodes":[
            {"body":"First pass looks good","createdAt":"2026-06-01T10:00:00Z","user":{"name":"Alice"}},
            {"body":"Please fix the edge case","createdAt":"2026-06-02T14:30:00Z","user":{"name":"Bob"}},
            {"body":"Plan: do the thing","createdAt":"2026-06-02T15:00:00Z","user":{"name":"Any App Name","isMe":true}}
        ]}}}}"#;
        let comments = parse_comments(json).unwrap();
        assert_eq!(comments.len(), 3);
        assert!(!comments[0].by_harness, "isMe absent means a person");
        assert!(
            comments[2].by_harness,
            "the harness's own comment is known by isMe, not by its name"
        );
        assert_eq!(comments[0].author, "Alice");
        assert_eq!(comments[0].body, "First pass looks good");
        assert_eq!(comments[0].created_at, "2026-06-01T10:00:00Z");
    }
    #[test]
    fn attachments_become_a_linked_resources_section() {
        // The shape of ECOM-600: Sentry's integration leaves the description
        // empty and puts the link here; the harness added its own run link.
        let json = br#"{"data":{"issue":{"attachments":{"nodes":[
            {"title":"TypeError: Failed to fetch","subtitle":"First seen 24 minutes ago",
             "url":"https://dilling-1m.sentry.io/issues/6912345678/","sourceType":"sentry"},
            {"title":"ai-harness run","subtitle":null,
             "url":"https://harness.example.com/runs/r-1","sourceType":null},
            {"title":"","subtitle":null,"url":"https://example.com/doc","sourceType":null},
            {"title":"empty url","url":"  "}
        ]}}}}"#;
        let resources = parse_attachments(json).unwrap();
        assert_eq!(resources.len(), 3, "an attachment without a url is dropped");
        assert_eq!(resources[0].source.as_deref(), Some("sentry"));
        assert_eq!(resources[2].title, "https://example.com/doc");

        let section =
            linked_resources_section(&resources, Some("https://harness.example.com")).unwrap();
        assert!(section.starts_with("## Linked resources"));
        assert!(section.contains(
            "- [TypeError: Failed to fetch](https://dilling-1m.sentry.io/issues/6912345678/) \
             — sentry (First seen 24 minutes ago)"
        ));
        assert!(
            !section.contains("ai-harness run"),
            "the harness's own link is noise"
        );

        assert_eq!(linked_resources_section(&[], None), None);
        assert!(parse_attachments(br#"{"data":{"issue":null}}"#)
            .unwrap()
            .is_empty());
    }

    /// What `harness linear comments` prints: the id, the reply it belongs
    /// to, and `is_harness` (not `by_harness`) — the names #505 asked for.
    #[test]
    fn a_comment_prints_its_id_parent_and_whether_the_harness_wrote_it() {
        let json = br#"{"data":{"issue":{"comments":{"nodes":[
            {"id":"c-1","body":"Which size chart?","createdAt":"2026-11-10T08:00:00Z",
             "parent":null,"user":{"name":"AI Harness","isMe":true}},
            {"id":"c-2","body":"The EU one","createdAt":"2026-11-10T09:00:00Z",
             "parent":{"id":"c-1"},"user":{"name":"Andrius"}}
        ]}}}}"#;
        let comments = parse_comments(json).unwrap();
        assert_eq!(comments[0].id, "c-1");
        assert_eq!(comments[0].parent_id, None);
        assert_eq!(comments[1].parent_id.as_deref(), Some("c-1"));
        let printed = serde_json::to_value(&comments[0]).unwrap();
        assert_eq!(printed["is_harness"], true);
        assert!(printed.get("by_harness").is_none());
        assert_eq!(printed["parent_id"], serde_json::Value::Null);
    }

    /// A page says whether there is another; the last one ends the read, and
    /// an issue that doesn't resolve is told apart from an empty thread.
    #[test]
    fn comment_pages_chain_to_the_end_and_a_missing_issue_is_reported() {
        let first = br#"{"data":{"issue":{"comments":{
            "nodes":[{"id":"c-1","body":"a","createdAt":"2026-11-10T08:00:00Z"}],
            "pageInfo":{"hasNextPage":true,"endCursor":"cur-1"}}}}}"#;
        let (page, next) = parse_comments_page(first).unwrap().unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(next.as_deref(), Some("cur-1"));

        let last = br#"{"data":{"issue":{"comments":{"nodes":[],
            "pageInfo":{"hasNextPage":false,"endCursor":"cur-9"}}}}}"#;
        let (page, next) = parse_comments_page(last).unwrap().unwrap();
        assert!(page.is_empty());
        assert_eq!(next, None, "no next page, whatever the cursor says");

        assert!(parse_comments_page(br#"{"data":{"issue":null}}"#)
            .unwrap()
            .is_none());
    }

    #[test]
    fn parse_comments_handles_missing_user() {
        let json = br#"{"data":{"issue":{"comments":{"nodes":[
            {"body":"Anonymous note","createdAt":"2026-06-03T09:00:00Z","user":null}
        ]}}}}"#;
        let comments = parse_comments(json).unwrap();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].author, "unknown");
    }
    #[test]
    fn parse_comments_handles_null_issue() {
        let json = br#"{"data":{"issue":null}}"#;
        let comments = parse_comments(json).unwrap();
        assert!(comments.is_empty());
    }
    #[test]
    fn parse_comments_handles_empty_nodes() {
        let json = br#"{"data":{"issue":{"comments":{"nodes":[]}}}}"#;
        let comments = parse_comments(json).unwrap();
        assert!(comments.is_empty());
    }
    #[test]
    fn parse_comments_surfaces_graphql_errors() {
        let json = br#"{"errors":[{"message":"authentication required"}]}"#;
        let err = parse_comments(json).unwrap_err();
        assert!(err.0.contains("authentication required"));
    }
}

#[cfg(test)]
mod auto_assign_tests {
    use super::assigned_by_the_move;

    fn moved(assignee: Option<&str>) -> Vec<u8> {
        let assignee = match assignee {
            Some(id) => serde_json::json!({ "id": id }),
            None => serde_json::Value::Null,
        };
        serde_json::to_vec(&serde_json::json!({
            "data": { "issueUpdate": { "success": true, "issue": { "assignee": assignee } } }
        }))
        .unwrap()
    }

    #[test]
    fn an_assignee_that_arrives_with_the_move_is_the_moves_doing() {
        // Unassigned before, assigned after: Linear's auto-assign to the mover.
        assert!(assigned_by_the_move(Some(&None), &moved(Some("app-user"))));
    }

    #[test]
    fn an_assignee_the_issue_already_had_is_left_alone() {
        let had = Some("henrik".to_string());
        assert!(!assigned_by_the_move(Some(&had), &moved(Some("henrik"))));
        // Even when the move changed it: that is not the auto-assign case.
        assert!(!assigned_by_the_move(Some(&had), &moved(Some("app-user"))));
    }

    #[test]
    fn nothing_is_cleared_when_unknown_or_still_unassigned() {
        // The read before the move failed: unknown is not "unassigned".
        assert!(!assigned_by_the_move(None, &moved(Some("app-user"))));
        // Unassigned before and after.
        assert!(!assigned_by_the_move(Some(&None), &moved(None)));
        // A response without the issue.
        let bare = br#"{"data":{"issueUpdate":{"success":true}}}"#;
        assert!(!assigned_by_the_move(Some(&None), bare));
    }
}
