import { describe, expect, it } from "vitest";
import type { EditorNode } from "@/types/authoring";
import { dependents, outline } from "./Outline";

const NODES: EditorNode[] = [
  { id: "start", bash: "x" },
  { id: "classify", bash: "x", depends_on: ["start"], group: "Intake" },
  { id: "plan", prompt: "x", depends_on: ["classify"] },
  { id: "kind", bash: "x", depends_on: ["classify"], group: "Intake" },
  { id: "ship", prompt: "x", depends_on: ["plan", "kind"] },
];
const shape = (query: string) =>
  outline(NODES, query).map((s) => [s.group, s.steps.map((n) => n.id)]);

describe("outline", () => {
  it("lists steps in order, a group's steps together under its first", () => {
    expect(shape("")).toEqual([
      [null, ["start"]],
      ["Intake", ["classify", "kind"]],
      [null, ["plan", "ship"]],
    ]);
  });

  it("finds steps by id, whatever the case", () => {
    expect(shape("PLA")).toEqual([[null, ["plan"]]]);
    expect(shape("nothing like it")).toEqual([]);
  });

  it("finds a whole group by its name", () => {
    expect(shape("intake")).toEqual([["Intake", ["classify", "kind"]]]);
  });
});

describe("dependents", () => {
  it("lists what each step leads to", () => {
    const after = dependents(NODES);
    expect(after.get("classify")).toEqual(["plan", "kind"]);
    expect(after.get("ship")).toBeUndefined();
  });
});
