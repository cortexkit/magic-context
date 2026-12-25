import { describe, expect, it } from "bun:test";
import {
  applyGlobalModelToConfig,
  extractProviderPrefixes,
  filterModelsByProvider,
} from "./global-model";

describe("global model helpers", () => {
  it("extracts unique sorted provider prefixes and ignores bare or malformed IDs", () => {
    expect(
      extractProviderPrefixes([
        "anthropic/claude-sonnet",
        "openai/gpt-5",
        "companion/ocgo-deepseek-v4.1-flash-low",
        "google/gemini-4-carbon-low",
        "gemini-4-carbon-low",
        "openai/gpt-5",
        "opencode/org/nested-model",
        "openai/",
        "   ",
        "anthropic/",
      ]),
    ).toEqual(["anthropic", "companion", "google", "openai", "opencode"]);

    expect(extractProviderPrefixes([])).toEqual([]);
  });

  it("filters models to provider/* when selected and returns all without a provider", () => {
    const models = [
      "openai/gpt-5",
      "anthropic/claude-sonnet",
      "openai/gpt-5-mini",
      "companion/ocgo-deepseek-v4.1-flash-low",
      "gemini-4-carbon-low",
    ];

    expect(filterModelsByProvider(models, "openai")).toEqual(["openai/gpt-5", "openai/gpt-5-mini"]);
    expect(filterModelsByProvider(models, "companion")).toEqual([
      "companion/ocgo-deepseek-v4.1-flash-low",
    ]);
    expect(filterModelsByProvider(models, "open")).toEqual([]);
    expect(filterModelsByProvider(models, undefined)).toEqual(models);
    expect(filterModelsByProvider(models, "")).toEqual(models);
    expect(filterModelsByProvider(models, "   ")).toEqual(models);
  });

  it("applies a global model to all four harnesses for both agents and preserves qualifiers and tasks", () => {
    const formData = {
      enabled: true,
      default_model: { model: "old/default" },
      historian: {
        opencode: {
          model: { model: "old/historian", variant: "high" },
          variant: "default-variant",
          fallback_models: ["old/fallback"],
          two_pass: true,
        },
        pi: {
          model: "old/pi-historian",
          thinking_level: "max",
        },
        omp: {
          model: { model: "old/omp-historian", thinking_level: "inherit" },
        },
      },
      dreamer: {
        disable: false,
        opencode: {
          model: { model: "old/dreamer", variant: "low" },
          tasks: { verify: { model: "task/verify", variant: "high" } },
        },
        pi: { model: "old/pi-dreamer" },
        omp: { model: "old/omp-dreamer" },
        antigravity: {
          model: { model: "old/agy-dreamer", effort: "xhigh" },
          effort: "low",
          tasks: { curate: { model: "task/curate" } },
        },
      },
    };

    const updated = applyGlobalModelToConfig(formData, {
      model: "anthropic/claude-sonnet",
      fallbackModels: ["anthropic/claude-haiku", "  ", "   "],
      applyTo: ["historian", "dreamer"],
    });

    const historian = updated.historian as Record<string, Record<string, unknown>>;
    expect(historian.opencode).toEqual({
      model: { model: "anthropic/claude-sonnet", variant: "high" },
      variant: "default-variant",
      fallback_models: ["anthropic/claude-haiku"],
      two_pass: true,
    });
    expect(historian.pi).toEqual({
      model: "anthropic/claude-sonnet",
      thinking_level: "max",
      fallback_models: ["anthropic/claude-haiku"],
    });
    expect(historian.omp).toEqual({
      model: { model: "anthropic/claude-sonnet", thinking_level: "inherit" },
      fallback_models: ["anthropic/claude-haiku"],
    });
    expect(historian.antigravity).toEqual({
      model: "anthropic/claude-sonnet",
      fallback_models: ["anthropic/claude-haiku"],
    });

    const dreamer = updated.dreamer as Record<string, unknown>;
    expect(dreamer.disable).toBe(false);
    expect(dreamer.opencode).toEqual({
      model: { model: "anthropic/claude-sonnet", variant: "low" },
      tasks: { verify: { model: "task/verify", variant: "high" } },
      fallback_models: ["anthropic/claude-haiku"],
    });
    expect(dreamer.pi).toEqual({
      model: "anthropic/claude-sonnet",
      fallback_models: ["anthropic/claude-haiku"],
    });
    expect(dreamer.omp).toEqual({
      model: "anthropic/claude-sonnet",
      fallback_models: ["anthropic/claude-haiku"],
    });
    expect(dreamer.antigravity).toEqual({
      model: { model: "anthropic/claude-sonnet", effort: "xhigh" },
      effort: "low",
      tasks: { curate: { model: "task/curate" } },
      fallback_models: ["anthropic/claude-haiku"],
    });

    expect(updated.enabled).toBe(true);
    expect(updated.default_model).toEqual({ model: "old/default" });
    // Input was not mutated.
    expect(formData.historian.opencode.model).toEqual({
      model: "old/historian",
      variant: "high",
    });
  });

  it("respects applyTo and leaves untargeted agents untouched", () => {
    const formData = {
      historian: {
        opencode: { model: "old/historian" },
        pi: { model: "old/pi" },
      },
      dreamer: {
        disable: true,
        opencode: { model: "old/dreamer", tasks: { verify: { model: "task/verify" } } },
      },
    };

    const onlyDreamer = applyGlobalModelToConfig(formData, {
      model: "companion/ocgo-deepseek-v4.1-flash-low",
      applyTo: ["dreamer"],
    });
    expect(onlyDreamer.historian).toEqual(formData.historian);
    const dreamer = onlyDreamer.dreamer as Record<string, Record<string, unknown>>;
    expect(dreamer.disable).toBe(true);
    expect(dreamer.opencode).toEqual({
      model: "companion/ocgo-deepseek-v4.1-flash-low",
      tasks: { verify: { model: "task/verify" } },
    });
    expect(dreamer.pi).toEqual({ model: "companion/ocgo-deepseek-v4.1-flash-low" });
    expect(dreamer.omp).toEqual({ model: "companion/ocgo-deepseek-v4.1-flash-low" });
    expect(dreamer.antigravity).toEqual({ model: "companion/ocgo-deepseek-v4.1-flash-low" });

    const onlyHistorian = applyGlobalModelToConfig(formData, {
      model: "gemini-4-carbon-low",
      fallbackModels: ["gemini-4-carbon-low-alt"],
      applyTo: ["historian"],
    });
    expect(onlyHistorian.dreamer).toEqual(formData.dreamer);
    expect(onlyHistorian.historian).toEqual({
      opencode: {
        model: "gemini-4-carbon-low",
        fallback_models: ["gemini-4-carbon-low-alt"],
      },
      pi: { model: "gemini-4-carbon-low", fallback_models: ["gemini-4-carbon-low-alt"] },
      omp: { model: "gemini-4-carbon-low", fallback_models: ["gemini-4-carbon-low-alt"] },
      antigravity: {
        model: "gemini-4-carbon-low",
        fallback_models: ["gemini-4-carbon-low-alt"],
      },
    });
  });

  it("keeps existing fallback_models when none are supplied and handles empty applyTo/model", () => {
    const formData = {
      historian: {
        opencode: { model: "old/model", fallback_models: ["old/fallback"] },
      },
    };

    const updated = applyGlobalModelToConfig(formData, {
      model: "new/model",
      fallbackModels: [],
      applyTo: ["historian"],
    });
    const historian = updated.historian as Record<string, Record<string, unknown>>;
    expect(historian.opencode).toEqual({
      model: "new/model",
      fallback_models: ["old/fallback"],
    });

    expect(applyGlobalModelToConfig(formData, { model: "new/model", applyTo: [] })).toEqual(
      formData,
    );
    expect(applyGlobalModelToConfig(formData, { model: "   ", applyTo: ["historian"] })).toEqual(
      formData,
    );
  });

  it("creates all four harness blocks when the config starts empty", () => {
    const updated = applyGlobalModelToConfig(
      {},
      {
        model: "gemini-4-carbon-low",
        applyTo: ["historian", "dreamer"],
      },
    );
    expect(updated).toEqual({
      historian: {
        opencode: { model: "gemini-4-carbon-low" },
        pi: { model: "gemini-4-carbon-low" },
        omp: { model: "gemini-4-carbon-low" },
        antigravity: { model: "gemini-4-carbon-low" },
      },
      dreamer: {
        opencode: { model: "gemini-4-carbon-low" },
        pi: { model: "gemini-4-carbon-low" },
        omp: { model: "gemini-4-carbon-low" },
        antigravity: { model: "gemini-4-carbon-low" },
      },
    });
  });
});
