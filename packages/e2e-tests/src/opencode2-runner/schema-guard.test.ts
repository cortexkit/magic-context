import { expect, test } from "bun:test";
import { requireSchemaGuard, schemaGeneration } from "./schema-guard";
import type { PluginActivationClient } from "./plugin-activation";

test("the schema oracle selects exact supported host generations and refuses unknown hosts", () => {
	expect(schemaGeneration("opencode v2.0.22")).toBe("2.0");
	expect(schemaGeneration("opencode v2.0.32")).toBe("2.0");
	expect(schemaGeneration("opencode v2.1.0")).toBe("2.1");
	expect(() => schemaGeneration("opencode v2.2.0")).toThrow(
		"No e2e LLM schema bundle",
	);
});

test("fixture readiness refuses a failed schema guard even when Magic Context is active", async () => {
	const client: PluginActivationClient = {
		event: {
			subscribe: async function* () {
				throw new Error("terminal inventory must not subscribe");
			},
		},
		plugin: {
			list: async () => ({
				data: [
					{ id: "opencode-magic-context", state: { status: "active" } },
					{
						id: "mc-e2e-llm-schema-guard",
						state: { status: "failed", error: "foreign Effect import" },
					},
				],
			}),
		},
	};
	await expect(requireSchemaGuard(client, "/private-fixture")).rejects.toThrow(
		"foreign Effect import",
	);
	client.plugin.list = async () => ({
		data: [{ id: "mc-e2e-llm-schema-guard", state: { status: "active" } }],
	});
	await expect(
		requireSchemaGuard(client, "/private-fixture"),
	).resolves.toBeUndefined();
});

test("an unpinned 2.2 host requires an exact external schema version", () => {
	expect(schemaGeneration("opencode v2.2.2", "2.2.2")).toBe("2.2");
	expect(() => schemaGeneration("opencode v2.2.2", "2.2.1")).toThrow("No e2e LLM schema bundle");
});

test("an unpinned 2.3 host requires its exact external schema rather than the pinned oracle", () => {
	expect(schemaGeneration("opencode v2.3.0", "2.3.0")).toBe("2.3");
	expect(() => schemaGeneration("opencode v2.3.0")).toThrow("No e2e LLM schema bundle");
	expect(() => schemaGeneration("opencode v2.3.0", "2.2.2")).toThrow("No e2e LLM schema bundle");
});

test("an unpinned 2.4 host requires its exact external schema rather than the pinned oracle", () => {
	expect(schemaGeneration("opencode v2.4.2", "2.4.2")).toBe("2.4");
	expect(() => schemaGeneration("opencode v2.4.2")).toThrow("No e2e LLM schema bundle");
	expect(() => schemaGeneration("opencode v2.4.2", "2.4.1")).toThrow("No e2e LLM schema bundle");
});

test("an unpinned 2.5 host requires its exact external schema rather than the pinned oracle", () => {
	expect(schemaGeneration("opencode v2.5.0", "2.5.0")).toBe("2.5");
	expect(() => schemaGeneration("opencode v2.5.0")).toThrow("No e2e LLM schema bundle");
	expect(() => schemaGeneration("opencode v2.5.0", "2.4.6")).toThrow("No e2e LLM schema bundle");
});

test("an unpinned 2.6 host requires its exact external schema rather than the pinned oracle", () => {
	expect(schemaGeneration("opencode v2.6.0", "2.6.0")).toBe("2.6");
	expect(() => schemaGeneration("opencode v2.6.0")).toThrow("No e2e LLM schema bundle");
	expect(() => schemaGeneration("opencode v2.6.0", "2.5.1")).toThrow("No e2e LLM schema bundle");
});

test("OpenCode 2.7 uses only the exact external schema", () => {
	expect(schemaGeneration("opencode v2.7.0", "2.7.0")).toBe("2.7");
	expect(() => schemaGeneration("opencode v2.7.0")).toThrow("No e2e LLM schema bundle");
	expect(() => schemaGeneration("opencode v2.7.0", "2.6.7")).toThrow("No e2e LLM schema bundle");
});
