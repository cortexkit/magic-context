import { afterEach, expect, it } from "bun:test";
import { join } from "node:path";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { LOCAL_FILES_ONLY_REFUSAL } from "@magic-context/core/hooks/magic-context/local-files-only";
import {
	cleanupTestTempDir,
	createTestTempDir,
} from "@magic-context/core/shared/test-temp-dir";
import historianCalibrationExtension from "./historian-calibration-extension";
import magicContextPiExtension, { __test } from "./index";
import { buildArgs, MAGIC_CONTEXT_PI_SUBAGENT_ENV } from "./subagent-runner";

type Handler = (event: unknown, ctx: unknown) => unknown;

const ENV = [MAGIC_CONTEXT_PI_SUBAGENT_ENV, "XDG_CONFIG_HOME", "XDG_DATA_HOME"];
const previous = ENV.map((name) => [name, process.env[name]] as const);
const directories: string[] = [];
afterEach(() => {
	for (const [name, value] of previous) {
		if (value === undefined) delete process.env[name];
		else process.env[name] = value;
	}
	for (const directory of directories.splice(0)) cleanupTestTempDir(directory);
	__test.clearPiInProcessSubagentInitContext();
});

/** Loads the startup extension of a child and returns what its handlers answer to one call. */
function load(hidden: boolean) {
	if (hidden) process.env[MAGIC_CONTEXT_PI_SUBAGENT_ENV] = "1";
	else delete process.env[MAGIC_CONTEXT_PI_SUBAGENT_ENV];
	const handlers: Handler[] = [];
	historianCalibrationExtension({
		registerFlag: () => undefined,
		getFlag: () => undefined,
		on: (event: string, handler: Handler) => {
			if (event === "tool_call") handlers.push(handler);
		},
	} as unknown as ExtensionAPI);
	return async (toolName: string, input: unknown) => {
		const event = { type: "tool_call", toolName, toolCallId: "call", input };
		for (const handler of handlers) {
			const result = await handler(event, {});
			if (result !== undefined) return result;
		}
		return undefined;
	};
}

it("a hidden child reads local files only", async () => {
	const call = load(true);
	const blocked = { block: true, reason: LOCAL_FILES_ONLY_REFUSAL };
	expect(await call("aft_outline", { target: "https://example.com" })).toEqual(
		blocked,
	);
	expect(await call("read", { path: "issue://12" })).toEqual(blocked);
	expect(await call("aft_outline", { target: "src" })).toBeUndefined();
	expect(await call("grep", { pattern: "https://" })).toBeUndefined();
});

it("a session without the hidden-child variable never gets the rule", async () => {
	const call = load(false);
	expect(await call("read", { path: "https://example.com" })).toBeUndefined();
});

it("the extension of a user's own session lets an address through", async () => {
	const { dir } = createTestTempDir("mc-pi-local-files-");
	directories.push(dir);
	process.env.XDG_CONFIG_HOME = join(dir, "config");
	process.env.XDG_DATA_HOME = join(dir, "data");
	delete process.env[MAGIC_CONTEXT_PI_SUBAGENT_ENV];
	const handlers: Handler[] = [];
	await magicContextPiExtension({
		events: { on: () => () => undefined },
		on: (event: string, handler: Handler) => {
			if (event === "tool_call") handlers.push(handler);
		},
		registerTool: () => undefined,
		registerFlag: () => undefined,
		registerCommand: () => undefined,
		registerEntryRenderer: () => undefined,
		appendEntry: () => undefined,
		sendMessage: () => undefined,
		sendUserMessage: () => undefined,
	} as unknown as ExtensionAPI);
	expect(handlers.length).toBeGreaterThan(0);
	const ctx = {
		cwd: dir,
		sessionManager: { getSessionId: () => "user", getBranch: () => [] },
	};
	for (const handler of handlers)
		expect(
			await handler(
				{
					type: "tool_call",
					toolName: "read",
					toolCallId: "call",
					input: { path: "https://example.com" },
				},
				ctx,
			),
		).toBeUndefined();
}, 15_000);

for (const targetHarness of ["pi", "omp"] as const) {
	for (const agent of [
		"dreamer-memory-mapper",
		"dreamer-docs",
		"dreamer-primer-investigator",
	]) {
		it(`the ${targetHarness} launcher loads that startup extension for ${agent}`, () => {
			const args = buildArgs(
				{ agent, systemPrompt: "s", userMessage: "u" },
				{
					targetHarness,
					historianCalibrationEntryPath: "/tmp/startup.js",
					ompToolConfigPath: "/tmp/tools.yml",
				},
			);
			expect(args[args.indexOf("/tmp/startup.js") - 1]).toBe("--extension");
		});
	}
}
