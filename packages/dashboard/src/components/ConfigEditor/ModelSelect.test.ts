import { describe, expect, it } from "bun:test";
import {
  commitTypedModelValue,
  getTypedModelSelection,
  groupModelsByProvider,
} from "./model-selection";

describe("ModelSelect provider groups", () => {
  it("sorts providers and keeps each provider's model order", () => {
    expect(groupModelsByProvider(["openai/z", "anthropic/sonnet", "openai/a/b"], "")).toEqual([
      ["anthropic", ["anthropic/sonnet"]],
      ["openai", ["openai/z", "openai/a/b"]],
    ]);
  });

  it.each([
    "constructor",
    "toString",
    "hasOwnProperty",
    "__proto__",
    "prototype",
  ])("groups models from provider %s", (provider) => {
    const models = [`${provider}/z`, `${provider}/a`];
    const groups = groupModelsByProvider([models[0], "openai/gpt-5", models[1]], "");
    expect(groups).toHaveLength(2);
    expect(groups).toContainEqual([provider, models]);
    expect(groups).toContainEqual(["openai", ["openai/gpt-5"]]);
  });

  it("groups models without a slash under other", () => {
    expect(groupModelsByProvider(["legacy", "other/model"], "")).toEqual([
      ["other", ["legacy", "other/model"]],
    ]);
  });

  it("filters by a case-insensitive substring of the entire model ID", () => {
    expect(
      groupModelsByProvider(["OpenAI/GPT-5", "OpenAI/whisper", "local/gpt-5"], "NaI/Gp"),
    ).toEqual([["OpenAI", ["OpenAI/GPT-5"]]]);
  });
});

describe("ModelSelect custom model entries", () => {
  it("commits an unlisted provider/model ID when discovered models exist", () => {
    const committed: string[] = [];

    expect(
      commitTypedModelValue("mistral/mistral-large", ["openai/gpt-5"], (model) => {
        committed.push(model);
      }),
    ).toEqual({ model: "mistral/mistral-large", hint: null, isListed: false });
    expect(committed).toEqual(["mistral/mistral-large"]);
  });

  it("rejects a slashless model ID with a visible hint", () => {
    const committed: string[] = [];

    expect(
      commitTypedModelValue("mistral-large", ["openai/gpt-5"], (model) => {
        committed.push(model);
      }),
    ).toEqual({
      model: null,
      hint: "Enter a model id in provider/model form",
      isListed: false,
    });
    expect(committed).toEqual([]);
    expect(getTypedModelSelection("mistral-large", ["openai/gpt-5"]).hint).toBe(
      "Enter a model id in provider/model form",
    );
  });
});
