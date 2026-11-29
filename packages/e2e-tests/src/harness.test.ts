import { describe, expect, it } from "bun:test";
import { TestHarness } from "./harness";

function harnessReturning(
  data: unknown,
  prompt = async () => ({ data }),
  withPromptDiagnostics = (run: () => Promise<unknown>) => run(),
): TestHarness {
  return Object.assign(Object.create(TestHarness.prototype), {
    clientInstance: { session: { prompt } },
    opencodeInstance: { stdout: () => "", stderr: () => "", withPromptDiagnostics },
    spawnOptions: {},
    // Each prompt starts a new user turn on the mock provider's prefix validator.
    mock: { newUserTurn: () => {} },
    expectMagicContext: false,
  });
}

describe("OpenCode prompt completion", () => {
  it("rejects an embedded assistant API error despite a successful SDK envelope", async () => {
    const h = harnessReturning({
      info: {
        role: "assistant",
        error: {
          name: "APIError",
          data: { message: "Not Found: Not found", statusCode: 404 },
        },
      },
      parts: [],
    });
    await expect(h.sendPrompt("session", "hello", { timeoutMs: 100 })).rejects.toThrow("404");
  });

  it("preserves a transport rejection while diagnostics outlast the prompt watchdog", async () => {
    const failure = new Error("prompt transport closed");
    const h = harnessReturning(undefined, async () => { throw failure; }, async (prompt) => {
      try {
        return await prompt();
      } catch (error) {
        await Bun.sleep(20);
        throw error;
      }
    });
    await expect(h.sendPrompt("session", "hello", { timeoutMs: 1 })).rejects.toBe(failure);
  });

  it("returns a successful assistant response unchanged", async () => {
    const data = { info: { role: "assistant", finish: "stop" }, parts: [] };
    await expect(harnessReturning(data).sendPrompt("session", "hello", { timeoutMs: 100 })).resolves.toEqual({ data });
  });
});
