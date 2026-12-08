import { describe, expect, it } from "vitest";
import {
  initialInputValues,
  inputsToSend,
  missingRequired,
  type InputSpecs,
} from "./workflow-inputs";

const specs: InputSpecs = {
  max: { type: "integer", default: "2" },
  "dry-run": { type: "boolean", default: "false" },
  mode: { options: ["nightly", "catch-up"] },
  release: { required: true },
};

describe("workflow inputs in a form", () => {
  it("start at their defaults, or what was saved", () => {
    expect(initialInputValues(specs)).toEqual({
      max: "2",
      "dry-run": "false",
      mode: "",
      release: "",
    });
    expect(initialInputValues(specs, { max: 5, release: "1.4" })).toMatchObject(
      {
        max: "5",
        release: "1.4",
      },
    );
    expect(initialInputValues(undefined)).toEqual({});
  });

  it("are sent in their type, leaving out empty ones", () => {
    expect(
      inputsToSend(specs, {
        max: "5",
        "dry-run": "true",
        mode: "",
        release: " x ",
      }),
    ).toEqual({ max: 5, "dry-run": true, release: "x" });
    // Not a number: sent as typed, for the server to refuse with a reason.
    expect(inputsToSend(specs, { max: "five" })).toEqual({ max: "five" });
    // A webhook template stays text.
    expect(inputsToSend(specs, { max: "{{body.count}}" }, true)).toEqual({
      max: "{{body.count}}",
    });
  });

  it("name the required ones still empty", () => {
    expect(missingRequired(specs, { release: "" })).toEqual(["release"]);
    expect(missingRequired(specs, { release: "1.4" })).toEqual([]);
  });
});
