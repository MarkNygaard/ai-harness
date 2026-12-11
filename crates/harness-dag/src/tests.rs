//! Unit tests for the DAG model, parser, scheduler, and variable substitution.

use crate::error::DagError;
use crate::graph::topological_layers;
use crate::model::{ContextMode, LinearAction, NodeKind, ScriptRuntime};
use crate::parse::parse_workflow;
use crate::vars::{substitute, VarContext};

// ── parsing ──────────────────────────────────────────────────────────────

#[test]
fn parses_node_kinds_and_defaults() {
    let yaml = r#"
name: demo
description: a demo
provider: claude
model: sonnet
nodes:
  - id: explore
    bash: "echo hi"
    timeout: 5000
  - id: plan
    depends_on: [explore]
    provider: claude
    model: opus
    context: fresh
    prompt: "plan it"
  - id: setup
    depends_on: [plan]
    command: harness-plan-setup
  - id: gen
    depends_on: [setup]
    script: "console.log(1)"
    runtime: bun
    deps: ["left-pad"]
  - id: review
    depends_on: [gen]
    loop:
      prompt: "review"
      until: REVIEW_CLEAN
      max_iterations: 5
"#;
    let wf = parse_workflow(yaml).expect("parse");
    assert_eq!(wf.name, "demo");
    assert_eq!(wf.provider.as_deref(), Some("claude"));
    assert_eq!(wf.nodes.len(), 5);

    let explore = wf.node("explore").unwrap();
    assert!(matches!(explore.kind, NodeKind::Bash(_)));
    assert_eq!(explore.timeout, Some(5000));
    // Default context is Shared.
    assert_eq!(explore.context, ContextMode::Shared);

    let plan = wf.node("plan").unwrap();
    assert_eq!(plan.context, ContextMode::Fresh);
    assert_eq!(plan.model.as_deref(), Some("opus"));
    assert!(plan.kind.is_ai());

    let gen = wf.node("gen").unwrap();
    match &gen.kind {
        NodeKind::Script { runtime, deps, .. } => {
            assert_eq!(*runtime, ScriptRuntime::Bun);
            assert_eq!(deps, &["left-pad"]);
        }
        other => panic!("expected script, got {other:?}"),
    }

    let review = wf.node("review").unwrap();
    match &review.kind {
        NodeKind::Loop(cfg) => {
            assert_eq!(cfg.until, "REVIEW_CLEAN");
            assert_eq!(cfg.max_iterations, 5);
            assert!(!cfg.fresh_context);
        }
        other => panic!("expected loop, got {other:?}"),
    }
}

#[test]
fn rejects_duplicate_node_ids() {
    let yaml = r#"
name: dup
nodes:
  - id: a
    bash: "x"
  - id: a
    bash: "y"
"#;
    assert!(matches!(
        parse_workflow(yaml),
        Err(DagError::DuplicateNodeId(id)) if id == "a"
    ));
}

#[test]
fn rejects_unknown_dependency() {
    let yaml = r#"
name: baddep
nodes:
  - id: a
    depends_on: [ghost]
    bash: "x"
"#;
    match parse_workflow(yaml) {
        Err(DagError::UnknownDependency { node, dep }) => {
            assert_eq!(node, "a");
            assert_eq!(dep, "ghost");
        }
        other => panic!("expected UnknownDependency, got {other:?}"),
    }
}

#[test]
fn parses_improvements_and_internal() {
    let yaml = "name: w
improvements:
  every: 10
internal: true
nodes:
  - id: a
    prompt: x
";
    let wf = parse_workflow(yaml).unwrap();
    assert_eq!(wf.improvements.map(|c| c.every), Some(10));
    assert!(wf.internal);

    let plain = parse_workflow(
        "name: w
nodes:
  - id: a
    prompt: x
",
    )
    .unwrap();
    assert!(plain.improvements.is_none() && !plain.internal);
}

#[test]
fn rejects_improvements_outside_the_range() {
    for every in [0, 2, 101] {
        let yaml = format!(
            "name: w
improvements:
  every: {every}
nodes:
  - id: a
    prompt: x
"
        );
        assert!(
            matches!(parse_workflow(&yaml), Err(crate::DagError::ImprovementsEvery(n)) if n == every),
            "{every}"
        );
    }
    // A misspelt key is refused, not silently ignored.
    assert!(parse_workflow(
        "name: w
improvements:
  evry: 10
nodes:
  - id: a
    prompt: x
"
    )
    .is_err());
}

#[test]
fn parses_workflow_ui_nav_and_report() {
    let yaml = r#"
name: security-audit
ui:
  nav:
    label: "Security Audit"
    icon: shield
  report:
    label: "Findings"
    verdict_node: deep-review
    scored: false
nodes:
  - id: deep-review
    prompt: "review"
"#;
    let wf = parse_workflow(yaml).unwrap();
    let ui = wf.ui.expect("ui present");
    let nav = ui.nav.expect("nav present");
    assert_eq!(nav.label, "Security Audit");
    assert_eq!(nav.icon.as_deref(), Some("shield"));
    let report = ui.report.expect("report present");
    assert_eq!(report.label, "Findings");
    assert_eq!(report.verdict_node.as_deref(), Some("deep-review"));
    assert!(!report.scored);
    // Defaults: no fix-actions (clean box), no status control.
    assert!(report.actions.is_empty());
    assert!(report.status.is_none());
}

#[test]
fn parses_report_actions_and_status() {
    use crate::model::{ReportAction, ReportStatus};
    let yaml = r#"
name: checkout-tests
ui:
  report:
    label: "Test cases"
    verdict_node: scenarios
    actions: [issue, ignore]
    status: pass_fail
nodes:
  - id: scenarios
    prompt: "list scenarios"
"#;
    let wf = parse_workflow(yaml).unwrap();
    let report = wf.ui.unwrap().report.unwrap();
    assert_eq!(
        report.actions,
        vec![ReportAction::Issue, ReportAction::Ignore]
    );
    assert_eq!(report.status, ReportStatus::PassFail);
}

#[test]
fn a_report_is_a_list_unless_it_asks_for_a_table() {
    use crate::model::ReportLayout;
    let report = |extra: &str| {
        let yaml = format!(
            "name: audit\nui:\n  report:\n    label: Tests\n{extra}nodes:\n  - id: a\n    bash: \"x\"\n"
        );
        parse_workflow(&yaml).unwrap().ui.unwrap().report.unwrap()
    };
    assert_eq!(report("").layout, ReportLayout::List);
    let table = report("    layout: table\n");
    assert_eq!(table.layout, ReportLayout::Table);
    // Round-trips, and the default stays out of the saved YAML.
    assert!(serde_json::to_string(&report(""))
        .unwrap()
        .find("layout")
        .is_none());
    assert!(serde_json::to_string(&table)
        .unwrap()
        .contains("\"layout\":\"table\""));
}

#[test]
fn a_report_applies_what_it_approves() {
    use crate::model::{ReportAction, ReportApply};
    let yaml = |actions: &str, apply: &str| {
        format!(
            "name: audit\nui:\n  report:\n    label: Tests\n    actions: [{actions}]\n{apply}nodes:\n  - id: a\n    bash: \"x\"\n"
        )
    };
    let wf = parse_workflow(&yaml(
        "approve, build",
        "    apply:\n      workflow: ecom-test-prune\n      label: Open PRs\n      categories: [delete, merge]\n",
    ))
    .unwrap();
    let report = wf.ui.unwrap().report.unwrap();
    assert!(report.actions.contains(&ReportAction::Approve));
    assert_eq!(
        report.apply,
        Some(ReportApply {
            workflow: "ecom-test-prune".into(),
            label: Some("Open PRs".into()),
            categories: vec!["delete".into(), "merge".into()],
        })
    );

    // Nothing to apply without the buttons that approve.
    let err = parse_workflow(&yaml("build", "    apply:\n      workflow: x\n")).unwrap_err();
    assert!(matches!(err, DagError::ReportApply(_)), "{err}");
    let err = parse_workflow(&yaml("approve", "    apply:\n      workflow: \" \"\n")).unwrap_err();
    assert!(matches!(err, DagError::ReportApply(_)), "{err}");
}

#[test]
fn a_scorer_node_is_named_and_passes_at_a_score_in_0_to_1() {
    let yaml = |scorer: &str| {
        format!(
            "name: task\nnodes:\n  - id: score-tests\n    prompt: \"grade\"\n    scorer:\n{scorer}"
        )
    };
    let wf = parse_workflow(&yaml(
        "      name: redundant-tests\n      pass_at: 0.7\n      description: Surplus tests\n",
    ))
    .unwrap();
    let scorer = wf.nodes[0].scorer.clone().unwrap();
    assert_eq!(scorer.name, "redundant-tests");
    assert_eq!(scorer.pass_at, 0.7);
    assert_eq!(scorer.description.as_deref(), Some("Surplus tests"));

    // pass_at defaults to 0.5, and a plain node has no scorer.
    let default = parse_workflow(&yaml("      name: x\n")).unwrap();
    assert_eq!(default.nodes[0].scorer.as_ref().unwrap().pass_at, 0.5);
    assert!(
        parse_workflow("name: p\nnodes:\n  - id: a\n    bash: \"x\"\n")
            .unwrap()
            .nodes[0]
            .scorer
            .is_none()
    );

    for bad in [
        "      name: Redundant Tests\n",
        "      name: x\n      pass_at: 1.5\n",
        "      name: x\n      pass_at: -0.1\n",
    ] {
        let err = parse_workflow(&yaml(bad)).unwrap_err();
        assert!(
            matches!(err, DagError::InvalidScorer { .. }),
            "{bad}: {err}"
        );
    }
}

#[test]
fn workflow_without_ui_parses_with_none() {
    let wf = parse_workflow("name: plain\nnodes:\n  - id: a\n    bash: \"x\"\n").unwrap();
    assert!(wf.ui.is_none());
}

#[test]
fn rejects_report_verdict_node_that_does_not_exist() {
    let yaml = r#"
name: bad-report
ui:
  report:
    label: "Findings"
    verdict_node: ghost
nodes:
  - id: a
    prompt: "x"
"#;
    match parse_workflow(yaml) {
        Err(DagError::ReportVerdictNodeUnknown(node)) => assert_eq!(node, "ghost"),
        other => panic!("expected ReportVerdictNodeUnknown, got {other:?}"),
    }
}

#[test]
fn rejects_unknown_node_output_reference() {
    let yaml = r#"
name: badref
nodes:
  - id: a
    prompt: "use $ghost.output here"
"#;
    match parse_workflow(yaml) {
        Err(DagError::UnknownNodeReference { node, referenced }) => {
            assert_eq!(node, "a");
            assert_eq!(referenced, "ghost");
        }
        other => panic!("expected UnknownNodeReference, got {other:?}"),
    }
}

#[test]
fn rejects_malformed_when_condition() {
    let yaml = r#"
name: badwhen
nodes:
  - id: a
    prompt: "x"
  - id: b
    depends_on: [a]
    when: "$a.output =="
    prompt: "y"
"#;
    assert!(matches!(
        parse_workflow(yaml),
        Err(DagError::InvalidCondition { .. })
    ));
}

#[test]
fn accepts_valid_when_and_node_reference() {
    let yaml = r#"
name: okrefs
nodes:
  - id: classify
    prompt: "classify"
  - id: act
    depends_on: [classify]
    when: "$classify.output.type == 'BUG'"
    prompt: "handle $classify.output"
"#;
    let wf = parse_workflow(yaml).unwrap();
    assert_eq!(wf.nodes.len(), 2);
    assert_eq!(
        wf.node("act").unwrap().when.as_deref(),
        Some("$classify.output.type == 'BUG'")
    );
}

#[test]
fn parses_and_propagates_node_category() {
    let yaml = r#"
name: cats
nodes:
  - id: plan
    category: planning
    prompt: "plan it"
  - id: build
    depends_on: [plan]
    prompt: "build it"
"#;
    let wf = parse_workflow(yaml).unwrap();
    assert_eq!(
        wf.node("plan").unwrap().category.as_deref(),
        Some("planning")
    );
    assert_eq!(wf.node("build").unwrap().category, None);
}

#[test]
fn parses_and_propagates_node_effort() {
    let yaml = r#"
name: efforts
nodes:
  - id: plan
    effort: max
    prompt: "plan it"
  - id: build
    depends_on: [plan]
    prompt: "build it"
"#;
    let wf = parse_workflow(yaml).unwrap();
    assert_eq!(wf.node("plan").unwrap().effort.as_deref(), Some("max"));
    assert_eq!(wf.node("build").unwrap().effort, None);
}

#[test]
fn parses_and_propagates_node_artifact() {
    let yaml = r#"
name: artifacts
nodes:
  - id: explore
    artifact: exploration.md
    prompt: "explore"
  - id: build
    depends_on: [explore]
    prompt: "build it"
"#;
    let wf = parse_workflow(yaml).unwrap();
    assert_eq!(
        wf.node("explore").unwrap().artifact.as_deref(),
        Some("exploration.md")
    );
    assert_eq!(wf.node("build").unwrap().artifact, None);
}

#[test]
fn rejects_node_without_body() {
    let yaml = r#"
name: nobody
nodes:
  - id: a
    depends_on: []
"#;
    assert!(matches!(
        parse_workflow(yaml),
        Err(DagError::NoNodeKind(id)) if id == "a"
    ));
}

#[test]
fn rejects_node_with_multiple_bodies() {
    let yaml = r#"
name: multi
nodes:
  - id: a
    bash: "x"
    prompt: "y"
"#;
    match parse_workflow(yaml) {
        Err(DagError::MultipleNodeKinds { node, found }) => {
            assert_eq!(node, "a");
            assert!(found.contains(&"bash") && found.contains(&"prompt"));
        }
        other => panic!("expected MultipleNodeKinds, got {other:?}"),
    }
}

#[test]
fn rejects_script_without_runtime() {
    let yaml = r#"
name: norun
nodes:
  - id: a
    script: "print(1)"
"#;
    assert!(matches!(
        parse_workflow(yaml),
        Err(DagError::ScriptMissingRuntime(id)) if id == "a"
    ));
}

#[test]
fn a_step_can_ask_for_a_known_mcp_server() {
    let yaml = r#"
name: m
nodes:
  - id: explore
    prompt: "look at the error"
    mcp: [sentry]
  - id: plain
    prompt: "no tools"
"#;
    let wf = parse_workflow(yaml).unwrap();
    assert_eq!(wf.nodes[0].mcp, vec![crate::McpUse::server("sentry")]);
    assert!(wf.nodes[1].mcp.is_empty());
}

#[test]
fn a_step_can_narrow_a_server_to_some_of_its_tools() {
    let yaml = r#"
name: m
nodes:
  - id: explore
    prompt: "look"
    mcp:
      - sentry
      - server: m365
        tools: [outlook_email_search]
"#;
    let wf = parse_workflow(yaml).unwrap();
    assert_eq!(
        wf.nodes[0].mcp,
        vec![
            crate::McpUse::server("sentry"),
            crate::McpUse {
                server: "m365".into(),
                tools: Some(vec!["outlook_email_search".into()]),
            },
        ]
    );
    // A bare name stays a bare name when written back out, so a workflow that
    // only ever said `mcp: [sentry]` round-trips unchanged.
    let out = serde_json::to_value(&wf.nodes[0].mcp).unwrap();
    assert_eq!(
        out,
        serde_json::json!(["sentry", {"server": "m365", "tools": ["outlook_email_search"]}])
    );
}

#[test]
fn one_node_may_post_its_output_to_linear() {
    let yaml = r#"
name: m
nodes:
  - id: work
    prompt: "x"
  - id: summary
    prompt: "y"
    depends_on: [work]
    linear_comment: true
"#;
    let wf = parse_workflow(yaml).unwrap();
    assert!(!wf.nodes[0].linear_comment);
    assert!(wf.nodes[1].linear_comment);

    let two = r#"
name: m
nodes:
  - id: a
    prompt: "x"
    linear_comment: true
  - id: b
    prompt: "y"
    linear_comment: true
"#;
    assert!(matches!(
        parse_workflow(two),
        Err(DagError::MultipleLinearComments(ids)) if ids == ["a", "b"]
    ));
}

#[test]
fn any_well_formed_server_name_parses_and_a_malformed_one_does_not() {
    // Which servers exist is the registry's business, checked at save time.
    let ok = r#"
name: m
nodes:
  - id: explore
    prompt: "x"
    mcp: [datadog]
"#;
    assert!(parse_workflow(ok).is_ok());
    let bad = r#"
name: m
nodes:
  - id: explore
    prompt: "x"
    mcp: ["Data Dog"]
"#;
    assert!(matches!(
        parse_workflow(bad),
        Err(DagError::InvalidMcpServerName { node, name }) if node == "explore" && name == "Data Dog"
    ));
}

// ── scheduling ─────────────────────────────────────────────────────────────

fn ids<'a>(wf: &'a crate::model::Workflow, layer: &[usize]) -> Vec<&'a str> {
    layer.iter().map(|&i| wf.nodes[i].id.as_str()).collect()
}

#[test]
fn layers_linear_chain() {
    let yaml = r#"
name: chain
nodes:
  - id: a
    bash: "x"
  - id: b
    depends_on: [a]
    bash: "x"
  - id: c
    depends_on: [b]
    bash: "x"
"#;
    let wf = parse_workflow(yaml).unwrap();
    let layers = topological_layers(&wf).unwrap();
    assert_eq!(layers.len(), 3);
    assert_eq!(ids(&wf, &layers[0]), ["a"]);
    assert_eq!(ids(&wf, &layers[1]), ["b"]);
    assert_eq!(ids(&wf, &layers[2]), ["c"]);
}

#[test]
fn layers_diamond_groups_parallel_nodes() {
    let yaml = r#"
name: diamond
nodes:
  - id: root
    bash: "x"
  - id: left
    depends_on: [root]
    bash: "x"
  - id: right
    depends_on: [root]
    bash: "x"
  - id: join
    depends_on: [left, right]
    bash: "x"
"#;
    let wf = parse_workflow(yaml).unwrap();
    let layers = topological_layers(&wf).unwrap();
    assert_eq!(layers.len(), 3);
    assert_eq!(ids(&wf, &layers[0]), ["root"]);
    assert_eq!(ids(&wf, &layers[1]), ["left", "right"]);
    assert_eq!(ids(&wf, &layers[2]), ["join"]);
}

#[test]
fn detects_cycle() {
    // a -> b -> a is not expressible as a self-loop here; build a 2-cycle.
    let yaml = r#"
name: cyclic
nodes:
  - id: a
    depends_on: [b]
    bash: "x"
  - id: b
    depends_on: [a]
    bash: "x"
"#;
    let wf = parse_workflow(yaml).unwrap();
    match topological_layers(&wf) {
        Err(DagError::Cycle(stuck)) => {
            assert!(stuck.contains(&"a".to_string()));
            assert!(stuck.contains(&"b".to_string()));
        }
        other => panic!("expected Cycle, got {other:?}"),
    }
}

// ── variable substitution ──────────────────────────────────────────────────

#[test]
fn substitutes_named_and_braced_vars() {
    let ctx = VarContext::new()
        .set("ARTIFACTS_DIR", "/run/42")
        .set("BASE_BRANCH", "main");
    let out = substitute("write to $ARTIFACTS_DIR on ${BASE_BRANCH}", &ctx).unwrap();
    assert_eq!(out, "write to /run/42 on main");
}

#[test]
fn substitutes_positional_args() {
    let ctx = VarContext::new().with_positional(vec!["one".into(), "two".into()]);
    let out = substitute("first=$1 second=$2", &ctx).unwrap();
    assert_eq!(out, "first=one second=two");
}

#[test]
fn passes_through_unrecognized_shell_vars() {
    let ctx = VarContext::new().set("BASE_BRANCH", "main");
    // $HOME and ${results} are not harness vars and must survive untouched.
    let out = substitute("cd $HOME && echo ${results} on $BASE_BRANCH", &ctx).unwrap();
    assert_eq!(out, "cd $HOME && echo ${results} on main");
}

#[test]
fn errors_on_recognized_but_missing_var() {
    let ctx = VarContext::new();
    match substitute("at $ARTIFACTS_DIR", &ctx) {
        Err(DagError::MissingVariable(name)) => assert_eq!(name, "ARTIFACTS_DIR"),
        other => panic!("expected MissingVariable, got {other:?}"),
    }
}

#[test]
fn workflow_round_trips_through_json() {
    let yaml = r#"
name: rt
nodes:
  - id: a
    prompt: "hi"
"#;
    let wf = parse_workflow(yaml).unwrap();
    let json = serde_json::to_string(&wf).unwrap();
    let back: crate::model::Workflow = serde_json::from_str(&json).unwrap();
    assert_eq!(wf, back);
}

#[test]
fn parses_node_hooks() {
    let yaml = r#"
name: hooks
nodes:
  - id: a
    prompt: "hi"
    hooks:
      pre_tool_use:
        - matcher: "Write|Edit"
          decision: deny
          reason: "read-only"
      post_tool_use:
        - matcher: "Read"
          additional_context: "check"
"#;
    let wf = parse_workflow(yaml).unwrap();
    let node = wf.nodes.iter().find(|n| n.id == "a").unwrap();
    let hooks = node.hooks.as_ref().unwrap();
    assert_eq!(hooks.pre_tool_use.len(), 1);
    assert_eq!(hooks.pre_tool_use[0].matcher.as_deref(), Some("Write|Edit"));
    assert_eq!(
        hooks.pre_tool_use[0].decision,
        Some(crate::model::HookDecision::Deny)
    );
    assert_eq!(hooks.pre_tool_use[0].reason.as_deref(), Some("read-only"));
    assert_eq!(hooks.post_tool_use.len(), 1);
    assert_eq!(
        hooks.post_tool_use[0].additional_context.as_deref(),
        Some("check")
    );
}

#[test]
fn node_without_hooks_is_none() {
    let yaml = r#"
name: no-hooks
nodes:
  - id: a
    prompt: "hi"
"#;
    let wf = parse_workflow(yaml).unwrap();
    assert!(wf.nodes[0].hooks.is_none());
}

#[test]
fn node_hooks_round_trips_through_json() {
    let yaml = r#"
name: hooks-rt
nodes:
  - id: a
    prompt: "hi"
    hooks:
      pre_tool_use:
        - matcher: "Bash"
          decision: deny
"#;
    let wf = parse_workflow(yaml).unwrap();
    let json = serde_json::to_string(&wf).unwrap();
    assert!(!json.contains("\"hooks\":null"));
    let back: crate::model::Workflow = serde_json::from_str(&json).unwrap();
    assert_eq!(wf, back);
}

#[test]
fn hooks_less_node_serializes_without_hooks_key() {
    let yaml = r#"
name: no-hooks
nodes:
  - id: a
    prompt: "hi"
"#;
    let wf = parse_workflow(yaml).unwrap();
    let json = serde_json::to_string(&wf).unwrap();
    assert!(!json.contains("\"hooks\""));
}

// ── linear steps ─────────────────────────────────────────────────────────

#[test]
fn parses_each_linear_action() {
    let yaml = r#"
name: demo
description: a demo
nodes:
  - id: start
    linear:
      move_state: In Progress
  - id: note
    depends_on: [start]
    linear:
      comment: "started from $TASK_TITLE"
  - id: tag
    depends_on: [note]
    linear:
      add_labels: ["in-harness", "automated"]
  - id: untag
    depends_on: [tag]
    linear:
      remove_labels: ["needs-triage"]
"#;
    let wf = parse_workflow(yaml).expect("parse");
    assert_eq!(
        wf.nodes[0].kind,
        NodeKind::Linear(LinearAction::MoveState("In Progress".into()))
    );
    assert_eq!(
        wf.nodes[1].kind,
        NodeKind::Linear(LinearAction::Comment("started from $TASK_TITLE".into()))
    );
    assert_eq!(
        wf.nodes[2].kind,
        NodeKind::Linear(LinearAction::AddLabels(vec![
            "in-harness".into(),
            "automated".into()
        ]))
    );
    assert_eq!(
        wf.nodes[3].kind,
        NodeKind::Linear(LinearAction::RemoveLabels(vec!["needs-triage".into()]))
    );
}

#[test]
fn a_linear_body_is_exclusive_with_other_bodies() {
    let yaml = r#"
name: demo
description: a demo
nodes:
  - id: both
    bash: "echo hi"
    linear:
      move_state: Done
"#;
    assert!(matches!(
        parse_workflow(yaml),
        Err(DagError::MultipleNodeKinds { .. })
    ));
}

#[test]
fn linear_text_is_substitutable_so_a_comment_can_carry_vars() {
    // `$plan.output` has to be collectable for validation, or a comment
    // referencing an upstream node would be rejected as an unknown reference.
    let node = crate::model::Node {
        id: "note".into(),
        depends_on: vec!["plan".into()],
        when: None,
        trigger_rule: crate::model::TriggerRule::AllSuccess,
        provider: None,
        model: None,
        effort: None,
        context: ContextMode::Fresh,
        category: None,
        group: None,
        artifact: None,
        timeout: None,
        retries: 0,
        output_format: None,
        hooks: None,
        mcp: vec![],
        browser: true,
        linear_comment: false,
        scorer: None,
        kind: NodeKind::Linear(LinearAction::Comment("see $plan.output".into())),
    };
    assert_eq!(node.substitutable_text(), vec!["see $plan.output"]);
}

#[test]
fn a_step_has_the_browser_unless_it_turns_it_off() {
    let wf = crate::parse::parse_workflow(
        "name: b\nnodes:\n  - id: build\n    prompt: x\n  - id: title\n    prompt: y\n    browser: false\n",
    )
    .unwrap();
    assert!(wf.nodes[0].browser, "on by default");
    assert!(!wf.nodes[1].browser);
    // Written only when it is off, so existing workflows serialize unchanged.
    let json = serde_json::to_value(&wf.nodes[0]).unwrap();
    assert!(json.get("browser").is_none(), "{json}");
    let json = serde_json::to_value(&wf.nodes[1]).unwrap();
    assert_eq!(json["browser"], serde_json::json!(false));
}

#[test]
fn a_route_with_a_prompt_gets_an_answer_schema_naming_its_routes() {
    let yaml = r#"
name: w
nodes:
  - id: kind
    route:
      prompt: "classify"
      routes:
        - { name: epic, description: has sub-issues }
        - { name: task }
"#;
    let wf = parse_workflow(yaml).unwrap();
    let node = wf.node("kind").unwrap();
    assert!(node.kind.is_ai());
    let schema = node.output_format.as_ref().expect("schema filled in");
    assert_eq!(
        schema["properties"]["route"]["enum"],
        serde_json::json!(["epic", "task"])
    );
}

#[test]
fn a_route_must_always_end_somewhere_and_name_its_routes_well() {
    let route = |body: &str| format!("name: w\nnodes:\n  - id: r\n    route:\n{body}");
    let bad = [
        // Rules only, no default: every rule can be false.
        "      routes:\n        - { name: a, when: \"$r.output.x == 'y'\" }\n        - { name: b, when: \"$r.output.x == 'z'\" }\n",
        // One route is no choice.
        "      prompt: p\n      routes:\n        - { name: a }\n",
        // A name a `when:` can't compare cleanly.
        "      prompt: p\n      routes:\n        - { name: \"needs review\" }\n        - { name: ok }\n",
        // Twice.
        "      prompt: p\n      routes:\n        - { name: a }\n        - { name: a }\n",
        // A default that isn't a route.
        "      prompt: p\n      routes:\n        - { name: a }\n        - { name: b }\n      default: c\n",
        // A misspelt key.
        "      prompt: p\n      routes:\n        - { name: a, desc: x }\n        - { name: b }\n",
    ];
    for body in bad {
        assert!(
            parse_workflow(&route(body)).is_err(),
            "should refuse:\n{body}"
        );
    }
    let good = "      routes:\n        - { name: a, when: \"$r.output.x == 'y'\" }\n        - { name: b }\n      default: b\n";
    let wf = parse_workflow(&route(good)).unwrap();
    assert!(!wf.node("r").unwrap().kind.is_ai(), "rules only: no model");
}

#[test]
fn a_route_rule_must_reference_real_nodes() {
    let yaml = "name: w\nnodes:\n  - id: r\n    route:\n      routes:\n        - { name: a, when: \"$ghost.output.x == 'y'\" }\n        - { name: b }\n      default: b\n";
    assert!(matches!(
        parse_workflow(yaml),
        Err(crate::DagError::UnknownNodeReference { .. })
    ));
}

#[test]
fn a_workflow_can_say_it_runs_epics_itself() {
    let wf =
        parse_workflow("name: w\nhandles_epics: true\nnodes:\n  - id: a\n    bash: x\n").unwrap();
    assert!(wf.handles_epics);
    let plain = parse_workflow("name: w\nnodes:\n  - id: a\n    bash: x\n").unwrap();
    assert!(!plain.handles_epics, "off unless asked for");
    // Round-trips, and stays out of the YAML when off.
    assert!(serde_yaml::to_string(&wf)
        .unwrap()
        .contains("handles_epics: true"));
    assert!(!serde_yaml::to_string(&plain)
        .unwrap()
        .contains("handles_epics"));
}

#[test]
fn effort_must_be_a_known_level() {
    for level in crate::model::EFFORT_LEVELS {
        let yaml = format!("name: e\nnodes:\n  - id: a\n    prompt: x\n    effort: {level}\n");
        assert!(parse_workflow(&yaml).is_ok(), "{level} should parse");
    }
    for bad in ["hgih", "High", "ultra"] {
        let yaml = format!("name: e\nnodes:\n  - id: a\n    prompt: x\n    effort: {bad}\n");
        match parse_workflow(&yaml) {
            Err(DagError::InvalidEffort { node, value }) => {
                assert_eq!((node.as_str(), value.as_str()), ("a", bad));
            }
            other => panic!("`{bad}` should be rejected, got {other:?}"),
        }
    }
}

/// The statuses a pre-run check compares with the issue's team: each once, a
/// variable left out (it is only known at run time), comments and labels ignored.
#[test]
fn linear_target_states_lists_each_literal_move_once() {
    let yaml = r#"
name: demo
nodes:
  - id: start
    linear: { move_state: In Progress }
  - id: note
    depends_on: [start]
    linear: { comment: "hello" }
  - id: back
    depends_on: [note]
    linear: { move_state: "  In Review " }
  - id: again
    depends_on: [back]
    linear: { move_state: In Progress }
  - id: chosen
    depends_on: [again]
    linear: { move_state: "$start.output" }
"#;
    let wf = parse_workflow(yaml).expect("parses");
    assert_eq!(wf.linear_target_states(), vec!["In Progress", "In Review"]);
}

#[test]
fn grafana_and_sentry_steps_parse_and_say_what_is_wrong() {
    let wf = parse_workflow(
        r#"
name: t
nodes:
  - id: g
    grafana:
      prometheus: 'rate(http_requests_total[5m])'
      start: now-1d
      step: 1h
  - id: s
    sentry:
      issue: "4512"
      latest_event: true
"#,
    )
    .unwrap();
    assert!(matches!(&wf.nodes[0].kind, NodeKind::Grafana(g) if g.step.as_deref() == Some("1h")));
    assert!(matches!(&wf.nodes[1].kind, NodeKind::Sentry(q) if q.latest_event));
    assert!(!wf.nodes[0].kind.is_ai());

    let bad = |yaml: &str| parse_workflow(yaml).unwrap_err().to_string();
    let e = bad("name: t\nnodes:\n  - id: g\n    grafana:\n      time: now\n");
    assert!(e.contains("needs `loki:` or `prometheus:`"), "{e}");
    let e = bad("name: t\nnodes:\n  - id: g\n    grafana:\n      loki: x\n      prometheus: y\n");
    assert!(e.contains("use one"), "{e}");
    let e = bad("name: t\nnodes:\n  - id: g\n    grafana:\n      loki: x\n      time: now\n      start: now-1d\n");
    assert!(e.contains("instant query"), "{e}");
    let e = bad("name: t\nnodes:\n  - id: g\n    grafana:\n      prometheus: x\n      limit: 5\n");
    assert!(e.contains("for Loki"), "{e}");
    // A typo is caught, not ignored.
    let e = bad("name: t\nnodes:\n  - id: g\n    grafana:\n      loki: x\n      stat: now\n");
    assert!(e.contains("stat"), "{e}");
    let e = bad("name: t\nnodes:\n  - id: s\n    sentry:\n      issue: '1'\n      period: 24h\n");
    assert!(e.contains("are for an `issues:` search"), "{e}");
    let e = bad("name: t\nnodes:\n  - id: s\n    sentry:\n      issues: ''\n      sort: newest\n");
    assert!(e.contains("not one of"), "{e}");
    let e = bad("name: t\nnodes:\n  - id: s\n    sentry: {}\n");
    assert!(e.contains("needs `issues:`"), "{e}");
    let e = bad("name: t\nnodes:\n  - id: s\n    bash: x\n    sentry:\n      issues: ''\n");
    assert!(e.contains("conflicting bodies"), "{e}");
}

#[test]
fn a_group_is_kept_on_the_node_and_in_the_run_graph() {
    let wf = parse_workflow(
        r#"
name: m
nodes:
  - id: plan
    prompt: "x"
  - id: lint
    bash: "true"
    depends_on: [plan]
    group: Checks
  - id: test
    bash: "true"
    depends_on: [plan]
    group: Checks
  - id: ship
    prompt: "y"
    depends_on: [lint, test]
"#,
    )
    .unwrap();
    // Two parallel steps are a group: nothing sits between them.
    assert_eq!(wf.nodes[1].group.as_deref(), Some("Checks"));
    assert_eq!(wf.nodes[2].group.as_deref(), Some("Checks"));
    assert_eq!(wf.nodes[0].group, None);
}

#[test]
fn a_group_with_an_outside_step_between_its_steps_is_refused() {
    let err = parse_workflow(
        r#"
name: m
nodes:
  - id: a
    prompt: "x"
    group: review
  - id: x
    prompt: "x"
    depends_on: [a]
  - id: b
    prompt: "x"
    depends_on: [x]
    group: review
"#,
    )
    .unwrap_err();
    assert!(
        matches!(&err, DagError::GroupNotFoldable { group, between }
            if group == "review" && between == "step `x`"),
        "{err}"
    );
}

#[test]
fn two_groups_that_interleave_are_refused() {
    // Each group alone has nothing in between; folded together they would
    // point at each other.
    let err = parse_workflow(
        r#"
name: m
nodes:
  - id: a
    prompt: "x"
    group: one
  - id: d
    prompt: "x"
    depends_on: [a, c]
    group: one
  - id: c
    prompt: "x"
    group: two
  - id: b
    prompt: "x"
    depends_on: [a, c]
    group: two
"#,
    )
    .unwrap_err();
    assert!(
        matches!(&err, DagError::GroupNotFoldable { group, between }
            if group == "one" && between == "group `two`"),
        "{err}"
    );
}

#[test]
fn a_cycle_is_not_blamed_on_a_group() {
    let wf = parse_workflow(
        r#"
name: m
nodes:
  - id: a
    prompt: "x"
    depends_on: [b]
    group: g
  - id: b
    prompt: "x"
    depends_on: [a]
"#,
    )
    .unwrap();
    assert!(matches!(topological_layers(&wf), Err(DagError::Cycle(_))));
}

#[test]
fn a_group_name_is_a_short_label() {
    let with = |name: &str| {
        parse_workflow(&format!(
            "name: m\nnodes:\n  - id: a\n    prompt: x\n    group: \"{name}\"\n"
        ))
    };
    assert!(with("Review loop").is_ok());
    assert!(matches!(with(""), Err(DagError::InvalidGroupName { .. })));
    assert!(matches!(
        with(" padded"),
        Err(DagError::InvalidGroupName { .. })
    ));
    assert!(matches!(
        with(&"x".repeat(49)),
        Err(DagError::InvalidGroupName { .. })
    ));
}
