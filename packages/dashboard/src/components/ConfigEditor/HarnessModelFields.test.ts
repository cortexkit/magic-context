import { describe, expect, it } from "bun:test";
import {
  fallbackEntries,
  modelCatalogForHarness,
  modelEntryWithModel,
  modelEntryWithQualifier,
  modelId,
  modelQualifier,
  thinkingLevelsForHarness,
} from "./harness-model-data";

describe("harness model entries", () => {
  it("selects each harness catalog from one generation pair without cross-leakage", () => {
    const catalogs = {
      opencode: ["openai/opencode-only", "anthropic/shared"],
      pi: ["github-copilot/pi-only", "anthropic/shared"],
      omp: ["opencode-zen/omp-only", "anthropic/shared"],
    };

    expect(modelCatalogForHarness(catalogs, "opencode")).toEqual([
      "openai/opencode-only",
      "anthropic/shared",
    ]);
    expect(modelCatalogForHarness(catalogs, "pi")).toEqual([
      "github-copilot/pi-only",
      "anthropic/shared",
    ]);
    expect(modelCatalogForHarness(catalogs, "omp")).toEqual([
      "opencode/omp-only",
      "anthropic/shared",
    ]);
  });

  it("keeps free-text provider/model values usable", () => {
    expect(modelEntryWithModel(undefined, "opencode", "private/model")).toBe("private/model");
    expect(modelEntryWithModel(undefined, "pi", "local/model")).toBe("local/model");
    expect(modelEntryWithModel(undefined, "omp", "private/omp-model")).toBe("private/omp-model");
  });

  it("writes only the selected harness qualifier", () => {
    const openCodeEntry = modelEntryWithQualifier("openai/gpt-5", "opencode", "high");
    const piEntry = modelEntryWithQualifier("openai/gpt-5", "pi", "high");
    const ompEntry = modelEntryWithQualifier("opencode/gpt-5", "omp", "auto");

    expect(openCodeEntry).toEqual({ model: "openai/gpt-5", variant: "high" });
    expect(piEntry).toEqual({ model: "openai/gpt-5", thinking_level: "high" });
    expect(ompEntry).toEqual({ model: "opencode/gpt-5", thinking_level: "auto" });
    expect(modelQualifier(openCodeEntry, "pi")).toBeUndefined();
    expect(modelQualifier(piEntry, "opencode")).toBeUndefined();
    expect(modelQualifier(ompEntry, "omp")).toBe("auto");
  });

  it("offers OMP's thinking-level superset without widening Pi", () => {
    expect(thinkingLevelsForHarness("omp")).toEqual([
      "off",
      "minimal",
      "low",
      "medium",
      "high",
      "xhigh",
      "max",
      "inherit",
      "auto",
    ]);
    expect(thinkingLevelsForHarness("pi")).not.toContain("auto");
  });

  it("keeps fallback entries separate and ignores malformed values", () => {
    const entries = fallbackEntries([
      "anthropic/claude-sonnet",
      { model: "openai/gpt-5", variant: "fast" },
      { model: 42 },
      null,
    ]);

    expect(entries).toEqual([
      "anthropic/claude-sonnet",
      { model: "openai/gpt-5", variant: "fast" },
    ]);
    expect(modelId(entries[1])).toBe("openai/gpt-5");
  });

  it("selects the Antigravity catalog untouched and tolerates older backends without one", () => {
    const catalogs = {
      opencode: ["openai/opencode-only"],
      pi: ["github-copilot/pi-only"],
      omp: ["opencode-zen/omp-only"],
      antigravity: [
        "gemini-4-carbon-low",
        "companion/ocgo-deepseek-v4.1-flash-low",
        "openai-codex/keep-as-is",
        "google-antigravity/keep-as-is-too",
      ],
    };

    expect(modelCatalogForHarness(catalogs, "antigravity")).toEqual(catalogs.antigravity);
    const { antigravity: _missing, ...withoutAntigravity } = catalogs;
    expect(modelCatalogForHarness(withoutAntigravity, "antigravity")).toEqual([]);
  });

  it("round-trips Antigravity bare and provider-prefixed models with the effort qualifier", () => {
    expect(modelEntryWithModel(undefined, "antigravity", "gemini-4-carbon-low")).toBe(
      "gemini-4-carbon-low",
    );
    expect(
      modelEntryWithModel(undefined, "antigravity", "companion/ocgo-deepseek-v4.1-flash-low"),
    ).toBe("companion/ocgo-deepseek-v4.1-flash-low");

    expect(thinkingLevelsForHarness("antigravity")).toEqual([
      "none",
      "low",
      "medium",
      "high",
      "xhigh",
      "max",
    ]);
    expect(thinkingLevelsForHarness("antigravity")).not.toContain("off");

    const effortEntry = modelEntryWithQualifier("gemini-4-carbon-low", "antigravity", "high");
    expect(effortEntry).toEqual({ model: "gemini-4-carbon-low", effort: "high" });
    expect(modelQualifier(effortEntry, "antigravity")).toBe("high");
    expect(modelQualifier(effortEntry, "pi")).toBeUndefined();
    expect(modelQualifier(effortEntry, "opencode")).toBeUndefined();

    expect(
      modelEntryWithModel(effortEntry, "antigravity", "companion/ocgo-deepseek-v4.1-flash-low"),
    ).toEqual({ model: "companion/ocgo-deepseek-v4.1-flash-low", effort: "high" });
    expect(modelEntryWithQualifier("gemini-4-carbon-low", "antigravity", undefined)).toBe(
      "gemini-4-carbon-low",
    );

    const entries = fallbackEntries([
      "gemini-4-carbon-low",
      { model: "companion/ocgo-deepseek-v4.1-flash-low", effort: "max" },
    ]);
    expect(entries).toEqual([
      "gemini-4-carbon-low",
      { model: "companion/ocgo-deepseek-v4.1-flash-low", effort: "max" },
    ]);
    expect(modelQualifier(entries[1], "antigravity")).toBe("max");
  });
});
