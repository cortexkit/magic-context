import { describe, expect, it } from "bun:test";
import {
  canonicalModelIdToOmp,
  canonicalModelIdToPi,
  ompModelIdToCanonical,
  piModelIdToCanonical,
} from "./model-ids";

describe("shared-config model IDs", () => {
  it("canonicalizes Pi provider prefixes", () => {
    expect(piModelIdToCanonical("openai-codex/gpt-5")).toBe("openai/gpt-5");
    expect(piModelIdToCanonical("google-antigravity/gemini-2.5-pro")).toBe("google/gemini-2.5-pro");
  });

  it("maps canonical provider prefixes back to Pi", () => {
    expect(canonicalModelIdToPi("openai/gpt-5")).toBe("openai-codex/gpt-5");
    expect(canonicalModelIdToPi("google/gemini-2.5-pro")).toBe("google-antigravity/gemini-2.5-pro");
  });

  it("maps OMP's opencode-zen alias without changing nested model ids", () => {
    expect(ompModelIdToCanonical("opencode-zen/org/model")).toBe("opencode/org/model");
    expect(canonicalModelIdToOmp("opencode/org/model")).toBe("opencode-zen/org/model");
    expect(ompModelIdToCanonical("openai-codex/gpt-5")).toBe("openai/gpt-5");
  });

  it("passes through unknown or malformed provider prefixes", () => {
    expect(piModelIdToCanonical("anthropic/claude-sonnet-4")).toBe("anthropic/claude-sonnet-4");
    expect(canonicalModelIdToPi("custom/model")).toBe("custom/model");
    expect(piModelIdToCanonical("gpt-5")).toBe("gpt-5");
  });

  it("passes through provider prefixes matching inherited object properties", () => {
    expect(piModelIdToCanonical("constructor/model")).toBe("constructor/model");
    expect(canonicalModelIdToPi("toString/model")).toBe("toString/model");
    expect(ompModelIdToCanonical("__proto__/model")).toBe("__proto__/model");
    expect(canonicalModelIdToOmp("hasOwnProperty/model")).toBe("hasOwnProperty/model");
  });
});
