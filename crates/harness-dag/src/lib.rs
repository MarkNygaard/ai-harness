//! # harness-dag
//!
//! The workflow DAG model, YAML loader, topological scheduler, and
//! template-variable substitution for the Harness orchestration layer.
//!
//! The format is a concise pipeline YAML, typed and validated in Rust. This
//! crate is execution-agnostic: it turns YAML into a
//! validated [`Workflow`], computes execution [`layers`](graph::topological_layers),
//! and renders templates ([`vars::substitute`]). Running the nodes (agent
//! adapters, worktrees, persistence) lives in the executor crates.
//!
//! ```
//! use harness_dag::{parse_workflow, topological_layers};
//!
//! let yaml = r#"
//! name: demo
//! nodes:
//!   - id: a
//!     bash: "echo hi"
//!   - id: b
//!     depends_on: [a]
//!     prompt: "summarize $ARTIFACTS_DIR"
//! "#;
//! let wf = parse_workflow(yaml).unwrap();
//! let layers = topological_layers(&wf).unwrap();
//! assert_eq!(layers.len(), 2);
//! ```

pub mod cond;
pub mod error;
pub mod exec;
pub mod graph;
pub mod inputs;
pub mod model;
pub mod parse;
pub mod signal;
pub mod usage_limit;
pub mod vars;

pub use cond::eval_when;
pub use error::DagError;
pub use exec::{
    run_workflow, run_workflow_streaming, Activity, ActivityKind, NodeBody, NodeMeta, NodeOutput,
    NodeRequest, NodeRun, NodeRunner, NodeStatus, ProgressSink, RunEvent, RunReport, RunStatus,
    RunnerError, Usage,
};
pub use graph::topological_layers;
pub use inputs::{env_name as input_env_name, resolve_inputs, InputType, WorkflowInput};
pub use model::{
    is_valid_mcp_server_name, is_valid_scorer_name, provider_takes_effort, ApprovalConfig,
    ContextMode, GrafanaStep, HookDecision, HookRule, ImprovementsConfig, LinearAction, LoopConfig,
    McpUse, Node, NodeHooks, NodeKind, ReportAction, ReportApply, ReportLayout, ReportStatus,
    RouteConfig, RouteOption, ScorerConfig, ScriptRuntime, SentryStep, TriggerRule, Workflow,
    WorkflowNav, WorkflowReport, WorkflowUi, EFFORT_LEVELS, IMPROVEMENTS_EVERY, SENTRY_SORTS,
};
pub use parse::parse_workflow;
pub use signal::{detect_signal, validate_signal};
pub use vars::{output_env_name, referenced_node_ids, substitute, VarContext, RECOGNIZED_VARS};

#[cfg(test)]
mod tests;
