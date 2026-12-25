import { describe, expect, test } from "bun:test";
import { parseStoredHarnessFilter, sessionHarnessOptions } from "./session-filter";

describe("Sessions harness filter", () => {
  test("offers OpenCode 2 beside OpenCode", () => {
    expect(sessionHarnessOptions).toContainEqual({ value: "opencode2", label: "OpenCode 2" });
  });

  test("restores a saved OpenCode 2 filter", () => {
    expect(parseStoredHarnessFilter("opencode2")).toBe("opencode2");
    expect(parseStoredHarnessFilter("opencode")).toBe("opencode");
  });

  test("offers and restores the Antigravity harness filter", () => {
    expect(sessionHarnessOptions).toContainEqual({ value: "antigravity", label: "Antigravity" });
    expect(parseStoredHarnessFilter("antigravity")).toBe("antigravity");
  });

  test("falls back to all for an unknown or empty saved value", () => {
    expect(parseStoredHarnessFilter("")).toBe("all");
    expect(parseStoredHarnessFilter("future-harness")).toBe("all");
  });
});
