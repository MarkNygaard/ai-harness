import { describe, expect, it } from "vitest";
import {
  emptyNode,
  fromYaml,
  nodeKind,
  nodeToDoc,
  prebuiltNode,
  toYaml,
} from "./workflow-yaml";
import type { EditorWorkflow, PrebuiltStep } from "@/types/authoring";
describe("nodeKind", () => {
  it("derives the kind from the active body field", () => {
    expect(nodeKind({ id: "a", prompt: "x" })).toBe("prompt");
    expect(nodeKind({ id: "a", bash: "x" })).toBe("bash");
    expect(nodeKind({ id: "a", command: "c" })).toBe("command");
    expect(nodeKind({ id: "a", script: "s", runtime: "bun" })).toBe("script");
    expect(
      nodeKind({
        id: "a",
        loop: { prompt: "", until: "D", max_iterations: 1 },
      }),
    ).toBe("loop");
    expect(nodeKind({ id: "a" })).toBe("prompt"); // default
  });
});

describe("emptyNode", () => {
  it("creates a node with the right body for each kind", () => {
    expect(nodeKind(emptyNode("bash", "x"))).toBe("bash");
    expect(nodeKind(emptyNode("loop", "x"))).toBe("loop");
    expect(emptyNode("script", "x").runtime).toBe("bun");
    expect(emptyNode("loop", "x").loop?.max_iterations).toBe(3);
  });
});

describe("toYaml / fromYaml round-trip", () => {
  it("keeps improvements, and leaves the key out when it is off", () => {
    const on: EditorWorkflow = {
      name: "w",
      nodes: [{ id: "a", prompt: "x" }],
      improvements: { every: 10 },
    };
    expect(toYaml(on)).toMatch(/improvements:\s+every: 10/);
    expect(fromYaml(toYaml(on)).improvements).toEqual({ every: 10 });
    const off: EditorWorkflow = {
      name: "w",
      nodes: [{ id: "a", prompt: "x" }],
    };
    expect(toYaml(off)).not.toContain("improvements");
    expect(fromYaml(toYaml(off)).improvements).toBeUndefined();
  });

  it("preserves workflow + node fields and drops empty ones", () => {
    const wf: EditorWorkflow = {
      name: "demo",
      provider: "pi",
      model: "kimi-coding/kimi-for-coding",
      nodes: [
        {
          id: "explore",
          provider: "claude",
          model: "sonnet",
          context: "fresh",
          prompt: "look",
        },
        {
          id: "review",
          depends_on: ["explore"],
          trigger_rule: "one_success",
          loop: {
            prompt: "review",
            until: "CLEAN",
            max_iterations: 5,
            provider: "pi",
            model: "kimi-coding/kimi-for-coding",
          },
        },
      ],
    };
    const yaml = toYaml(wf);
    expect(yaml).toContain("name: demo");
    expect(yaml).not.toContain("description"); // empty/undefined dropped

    const back = fromYaml(yaml);
    expect(back.name).toBe("demo");
    expect(back.provider).toBe("pi");
    expect(back.nodes).toHaveLength(2);
    expect(back.nodes[0].prompt).toBe("look");
    expect(back.nodes[0].context).toBe("fresh");
    expect(back.nodes[1].depends_on).toEqual(["explore"]);
    expect(back.nodes[1].trigger_rule).toBe("one_success");
    expect(back.nodes[1].loop?.max_iterations).toBe(5);
    expect(back.nodes[1].loop?.provider).toBe("pi");
  });

  it("tolerates a minimal / empty document", () => {
    const wf = fromYaml("name: tiny\nnodes: []\n");
    expect(wf.name).toBe("tiny");
    expect(wf.nodes).toEqual([]);
    expect(fromYaml("").name).toBe("untitled");
  });

  it("round-trips cancel, when, category, artifact, and output_format (the idea-to-pr gate)", () => {
    const yaml = `name: gated
nodes:
  - id: validate
    command: validate
    category: validation
    artifact: exploration.md
    output_format:
      type: object
      properties:
        passed: { type: boolean }
  - id: abort-on-invalid
    depends_on: [validate]
    when: "$validate.output.passed != 'true'"
    cancel: "validation failed"
  - id: finalize-pr
    depends_on: [validate]
    when: "$validate.output.passed == 'true'"
    command: finalize-pr
`;
    // Load → save → reload must preserve every field (no silent body loss).
    const back = fromYaml(toYaml(fromYaml(yaml)));
    const validate = back.nodes.find((n) => n.id === "validate")!;
    const abort = back.nodes.find((n) => n.id === "abort-on-invalid")!;
    expect(nodeKind(abort)).toBe("cancel");
    expect(abort.cancel).toBe("validation failed");
    expect(abort.when).toBe("$validate.output.passed != 'true'");
    expect(validate.category).toBe("validation");
    expect(validate.artifact).toBe("exploration.md");
    expect(validate.output_format).toMatchObject({ type: "object" });
    expect(abort.artifact).toBeUndefined();
  });

  it("keeps mcp, retries and hooks, which the canvas has no controls for", () => {
    const src = `name: wf
nodes:
  - id: explore
    prompt: look
    mcp: [sentry]
    linear_comment: true
    browser: false
    retries: 2
    scorer:
      name: redundant-tests
      pass_at: 0.7
    hooks:
      pre_tool_use:
        - matcher: Bash
          decision: deny
  - id: plain
    prompt: x
`;
    const wf = fromYaml(src);
    expect(wf.nodes[0].mcp).toEqual(["sentry"]);
    const back = fromYaml(toYaml(wf));
    expect(back.nodes[0].mcp).toEqual(["sentry"]);
    expect(back.nodes[0].linear_comment).toBe(true);
    expect(back.nodes[1].linear_comment).toBeUndefined();
    expect(back.nodes[0].browser).toBe(false);
    // On is the default and is never written out.
    expect(back.nodes[1].browser).toBeUndefined();
    expect(toYaml(back)).not.toMatch(/browser: true/);
    expect(back.nodes[0].retries).toBe(2);
    expect(back.nodes[0].scorer).toEqual({
      name: "redundant-tests",
      pass_at: 0.7,
    });
    expect(back.nodes[1].scorer).toBeUndefined();
    expect(back.nodes[0].hooks).toEqual({
      pre_tool_use: [{ matcher: "Bash", decision: "deny" }],
    });
    // Nothing is invented for a node that had none.
    expect(toYaml(back)).not.toMatch(/plain[\s\S]*mcp/);
    expect(back.nodes[1].mcp).toBeUndefined();
  });

  it("keeps both mcp shapes: a bare server and one narrowed to some tools", () => {
    const src = `name: wf
nodes:
  - id: triage
    prompt: look
    mcp:
      - sentry
      - server: notion
        tools: [search, fetch]
`;
    const wf = fromYaml(src);
    const want = ["sentry", { server: "notion", tools: ["search", "fetch"] }];
    expect(wf.nodes[0].mcp).toEqual(want);
    const text = toYaml(wf);
    expect(fromYaml(text).nodes[0].mcp).toEqual(want);
    // Written back as the same mapping, not flattened to a name.
    expect(text).toMatch(
      /- server: notion\n\s+tools:\n\s+- search\n\s+- fetch/,
    );
  });

  it("drops mcp entries the server could not read", () => {
    const wf = fromYaml(`name: wf
nodes:
  - id: a
    prompt: x
    mcp: [sentry, 3, { tools: [x] }]
`);
    expect(wf.nodes[0].mcp).toEqual(["sentry"]);
  });
});

describe("prebuiltNode", () => {
  it("clones the template node with a fresh id and no inbound deps or when", () => {
    const step: PrebuiltStep = {
      id: "validate",
      label: "Validate",
      description: "x",
      node: {
        id: "validate",
        command: "validate",
        category: "validation",
        provider: "pi",
        model: "kimi-code/kimi-for-coding",
        depends_on: ["upstream"],
        when: "$upstream.output.passed == 'true'",
      },
    };
    const node = prebuiltNode(step, "validate-2");
    expect(node.id).toBe("validate-2");
    expect(node.depends_on).toEqual([]);
    expect(node.when).toBeUndefined();
    expect(nodeKind(node)).toBe("command");
    expect(node.command).toBe("validate");
    expect(node.category).toBe("validation");
    // The template object is not mutated.
    expect(step.node.id).toBe("validate");
    expect(step.node.depends_on).toEqual(["upstream"]);
    expect(step.node.when).toBe("$upstream.output.passed == 'true'");
  });
});

it("round-trips artifact through toYaml/fromYaml", () => {
  const wf: EditorWorkflow = {
    name: "demo",
    nodes: [
      {
        id: "explore",
        prompt: "explore",
        artifact: "exploration.md",
      },
      {
        id: "build",
        prompt: "build",
      },
    ],
  };
  const yaml = toYaml(wf);
  expect(yaml).toContain("artifact: exploration.md");
  const back = fromYaml(yaml);
  expect(back.nodes[0].artifact).toBe("exploration.md");
  expect(back.nodes[1].artifact).toBeUndefined();
});

describe("ui block round-trip", () => {
  it("preserves nav + report through toYaml/fromYaml", () => {
    const wf: EditorWorkflow = {
      name: "scenarios",
      nodes: [{ id: "refine", prompt: "x" }],
      ui: {
        nav: { label: "Test Scenarios", icon: "checklist" },
        report: {
          label: "Scenarios",
          verdict_node: "refine",
          scored: false,
          status: "pass_fail",
          actions: ["build", "ignore"],
          layout: "table",
        },
      },
    };
    const yaml = toYaml(wf);
    expect(yaml).toContain("label: Test Scenarios");
    expect(yaml).toContain("verdict_node: refine");
    expect(yaml).toContain("status: pass_fail");
    expect(yaml).toContain("layout: table");
    expect(fromYaml(yaml).ui?.report?.layout).toBe("table");

    const back = fromYaml(yaml);
    expect(back.ui?.nav).toEqual({
      label: "Test Scenarios",
      icon: "checklist",
    });
    expect(back.ui?.report?.verdict_node).toBe("refine");
    expect(back.ui?.report?.scored).toBe(false);
    expect(back.ui?.report?.status).toBe("pass_fail");
    expect(back.ui?.report?.actions).toEqual(["build", "ignore"]);
  });

  it("keeps a report's apply workflow through a save", () => {
    const yaml = toYaml({
      name: "audit",
      nodes: [{ id: "report", prompt: "p" }],
      ui: {
        nav: null,
        report: {
          label: "Tests",
          verdict_node: "report",
          scored: false,
          actions: ["approve", "build"],
          apply: {
            workflow: "ecom-test-prune",
            label: "Open PRs",
            categories: ["delete", "merge"],
          },
        },
      },
    });
    expect(yaml).toContain("workflow: ecom-test-prune");
    expect(fromYaml(yaml).ui?.report?.apply).toEqual({
      workflow: "ecom-test-prune",
      label: "Open PRs",
      categories: ["delete", "merge"],
    });
  });

  it("omits the ui block entirely when absent, and drops default status", () => {
    // No ui → no `ui:` key at all.
    expect(
      toYaml({ name: "n", nodes: [{ id: "a", prompt: "p" }] }),
    ).not.toContain("ui:");
    // `status: none` is the implicit default and must not be serialized.
    const yaml = toYaml({
      name: "n",
      nodes: [{ id: "a", prompt: "p" }],
      ui: {
        nav: null,
        report: {
          label: "R",
          verdict_node: null,
          scored: false,
          status: "none",
          layout: "list",
        },
      },
    });
    expect(yaml).not.toContain("status:");
    expect(yaml).not.toContain("layout:");
    expect(yaml).not.toContain("verdict_node:"); // null dropped
    expect(fromYaml(yaml).ui?.report?.label).toBe("R");
  });

  it("drops an empty ui block (no label) rather than writing junk", () => {
    const yaml = toYaml({
      name: "n",
      nodes: [{ id: "a", prompt: "p" }],
      ui: { nav: { label: "", icon: null }, report: null },
    });
    expect(yaml).not.toContain("ui:");
    expect(fromYaml(yaml).ui).toBeUndefined();
  });
});

it("round-trips effort through toYaml/fromYaml", () => {
  const wf: EditorWorkflow = {
    name: "demo",
    nodes: [
      { id: "plan", prompt: "plan", effort: "max" },
      { id: "build", prompt: "build" },
    ],
  };
  const yaml = toYaml(wf);
  expect(yaml).toContain("effort: max");
  const back = fromYaml(yaml);
  expect(back.nodes[0].effort).toBe("max");
  expect(back.nodes[1].effort).toBeUndefined();
});

describe("nodeToDoc", () => {
  it("keeps what a workflow file would hold, and nothing empty", () => {
    const doc = nodeToDoc({
      id: "file-issue",
      depends_on: [],
      bash: "harness linear create-issue --team ECOM",
      provider: "",
      mcp: [],
      linear_comment: false,
      timeout: 60000,
    });
    expect(doc).toEqual({
      id: "file-issue",
      bash: "harness linear create-issue --team ECOM",
      timeout: 60000,
    });
  });
});

describe("handles_epics", () => {
  it("survives a round-trip, and is left out when off", () => {
    const on = fromYaml(
      toYaml({
        name: "t",
        handles_epics: true,
        nodes: [{ id: "a", bash: "x" }],
      }),
    );
    expect(on.handles_epics).toBe(true);
    const off = toYaml({ name: "t", nodes: [{ id: "a", bash: "x" }] });
    expect(off).not.toContain("handles_epics");
  });
});

describe("route steps", () => {
  it("detects the kind and starts with two routes and a default", () => {
    const fresh = emptyNode("route", "kind");
    expect(nodeKind(fresh)).toBe("route");
    expect(fresh.route?.routes.map((r) => r.name)).toEqual(["a", "b"]);
    expect(fresh.route?.default).toBe("b");
  });

  it("round-trips through YAML, keeping only what is set", () => {
    const wf: EditorWorkflow = {
      name: "demo",
      nodes: [
        {
          id: "kind",
          route: {
            prompt: "epic or task?",
            routes: [
              {
                name: "epic",
                description: "has sub-issues",
                when: "$fetch.output.children > 0",
              },
              { name: "task", description: "", when: undefined },
            ],
            default: "task",
          },
        },
      ],
    };
    const text = toYaml(wf);
    expect(text).not.toContain("description: ''");
    expect(fromYaml(text).nodes[0].route).toEqual({
      prompt: "epic or task?",
      routes: [
        {
          name: "epic",
          description: "has sub-issues",
          when: "$fetch.output.children > 0",
        },
        { name: "task" },
      ],
      default: "task",
    });
  });
});

describe("linear steps", () => {
  it("detects the kind and starts on move_state", () => {
    expect(nodeKind({ id: "a", linear: { move_state: "In Review" } })).toBe(
      "linear",
    );
    expect(nodeKind({ id: "a", linear: { comment: "hi" } })).toBe("linear");
    expect(emptyNode("linear", "x").linear).toEqual({ move_state: "" });
  });

  it("round-trips each action through YAML", () => {
    // The server parses `linear:` as a one-of, so a round-trip that merged or
    // dropped keys would produce a workflow it rejects as conflicting bodies.
    const wf: EditorWorkflow = {
      name: "demo",
      description: "d",
      nodes: [
        { id: "start", linear: { move_state: "In Progress" } },
        {
          id: "note",
          depends_on: ["start"],
          linear: { comment: "on $TASK_TITLE" },
        },
        { id: "tag", depends_on: ["note"], linear: { add_labels: ["a", "b"] } },
        { id: "untag", depends_on: ["tag"], linear: { remove_labels: ["c"] } },
      ],
    };
    const back = fromYaml(toYaml(wf));
    expect(back.nodes.map((n) => n.linear)).toEqual([
      { move_state: "In Progress" },
      { comment: "on $TASK_TITLE" },
      { add_labels: ["a", "b"] },
      { remove_labels: ["c"] },
    ]);
    expect(back.nodes.every((n) => nodeKind(n) === "linear")).toBe(true);
  });
});

describe("grafana and sentry steps", () => {
  it("keep their kind while the query is still blank", () => {
    const g = emptyNode("grafana", "g");
    expect(nodeKind(g)).toBe("grafana");
    expect(nodeToDoc(g).grafana).toEqual({ loki: "", start: "now-1d" });
    const s = emptyNode("sentry", "s");
    expect(nodeKind(s)).toBe("sentry");
    expect(nodeToDoc({ ...s, sentry: { issue: "" } }).sentry).toEqual({
      issue: "",
    });
  });

  it("round-trip through YAML, dropping unset options", () => {
    const wf: EditorWorkflow = {
      name: "w",
      nodes: [
        {
          id: "g",
          depends_on: [],
          grafana: {
            prometheus: "up",
            start: "now-7d",
            end: "",
            step: "1h",
          },
        },
        {
          id: "s",
          depends_on: ["g"],
          sentry: { issue: "4512", latest_event: false },
        },
      ],
    };
    const back = fromYaml(toYaml(wf));
    expect(back.nodes[0].grafana).toEqual({
      prometheus: "up",
      start: "now-7d",
      step: "1h",
    });
    expect(nodeKind(back.nodes[1])).toBe("sentry");
    expect(back.nodes[1].sentry).toEqual({ issue: "4512" });
  });
});

describe("workflow inputs", () => {
  it("survive a save from the canvas, written above the nodes", () => {
    const yamlText = `name: start-ready-issues
inputs:
  max:
    description: How many issues to start
    type: integer
    default: "2"
nodes:
  - id: a
    bash: echo $INPUT_MAX
`;
    const wf = fromYaml(yamlText);
    expect(wf.inputs?.max?.type).toBe("integer");
    const out = toYaml(wf);
    expect(out.indexOf("inputs:")).toBeLessThan(out.indexOf("nodes:"));
    expect(fromYaml(out).inputs).toEqual(wf.inputs);
    // A workflow without inputs doesn't gain an empty block.
    expect(toYaml({ ...wf, inputs: {} })).not.toContain("inputs:");
  });
});

describe("group", () => {
  it("round-trips a step's group and writes nothing for a step without one", () => {
    const wf = fromYaml(
      [
        "name: d",
        "nodes:",
        "  - id: a",
        "    bash: x",
        "    group: Review loop",
        "  - id: b",
        "    bash: y",
        "",
      ].join("\n"),
    );
    expect(wf.nodes.map((n) => n.group)).toEqual(["Review loop", undefined]);
    const again = fromYaml(toYaml(wf));
    expect(again.nodes.map((n) => n.group)).toEqual(["Review loop", undefined]);
    expect(nodeToDoc(wf.nodes[1])).not.toHaveProperty("group");
  });

  it("is not carried by a step inserted from the palette", () => {
    const step: PrebuiltStep = {
      id: "validate",
      label: "Validate",
      description: "x",
      node: { id: "validate", command: "validate", group: "Checks" },
    };
    expect(prebuiltNode(step, "validate-2").group).toBeUndefined();
  });
});
