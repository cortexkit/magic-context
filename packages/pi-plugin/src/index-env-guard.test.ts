import { afterEach, describe, expect, it, mock } from "bun:test";
import { join } from "node:path";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import {
	cleanupTestTempDir,
	createTestTempDir,
} from "@magic-context/core/shared/test-temp-dir";

import magicContextPiExtension, { __test } from "./index";
import { MAGIC_CONTEXT_PI_SUBAGENT_ENV } from "./subagent-runner";

const originalEnv = {
	MAGIC_CONTEXT_PI_SUBAGENT: process.env.MAGIC_CONTEXT_PI_SUBAGENT,
	MAGIC_CONTEXT_TEST_DATA_DIR: process.env.MAGIC_CONTEXT_TEST_DATA_DIR,
	XDG_CONFIG_HOME: process.env.XDG_CONFIG_HOME,
	XDG_DATA_HOME: process.env.XDG_DATA_HOME,
};

function restoreEnv() {
	for (const [key, value] of Object.entries(originalEnv)) {
		if (value === undefined) delete process.env[key];
		else process.env[key] = value;
	}
}

const tempRoots: string[] = [];

function isolateXdgEnv() {
	const root = createTestTempDir("magic-context-pi-index-test-").dir;
	tempRoots.push(root);
	process.env.XDG_CONFIG_HOME = join(root, "config");
	// An unrelated Pi/OMP process must not block migration of this test store.
	process.env.MAGIC_CONTEXT_TEST_DATA_DIR = join(root, "data");
	delete process.env.XDG_DATA_HOME;
}

function createCountingPi() {
	const events: string[] = [];
	const tools: string[] = [];
	const flags: string[] = [];
	const commands: string[] = [];
	const entryRenderers: string[] = [];
	const pi = {
		events: { on: mock(() => () => undefined) },
		on: mock((event: string) => {
			events.push(event);
		}),
		registerTool: mock((tool: { name?: string }) => {
			tools.push(tool.name ?? "<unnamed>");
		}),
		registerFlag: mock((name: string) => {
			flags.push(name);
		}),
		registerCommand: mock((name: string) => {
			commands.push(name);
		}),
		registerEntryRenderer: mock((customType: string) => {
			entryRenderers.push(customType);
		}),
		appendEntry: mock(() => undefined),
		sendMessage: mock(() => undefined),
		sendUserMessage: mock(() => undefined),
	} as unknown as ExtensionAPI;
	return { pi, events, tools, flags, commands, entryRenderers };
}

afterEach(() => {
	restoreEnv();
	for (const root of tempRoots.splice(0)) cleanupTestTempDir(root);
	// Clear the process-global marker context so one test's full init does not
	// leak into the next (the holder lives on globalThis, not module state).
	__test.clearPiInProcessSubagentInitContext();
});

describe("Pi full extension subagent env guard", () => {
	it("no-ops before registering anything inside Magic Context Pi subagents", async () => {
		isolateXdgEnv();
		process.env[MAGIC_CONTEXT_PI_SUBAGENT_ENV] = "1";
		const registrations = createCountingPi();

		await magicContextPiExtension(registrations.pi);

		expect(registrations.events).toEqual([]);
		expect(registrations.tools).toEqual([]);
		expect(registrations.flags).toEqual([]);
		expect(registrations.commands).toEqual([]);
		expect(registrations.entryRenderers).toEqual([]);
	});

	it("registers the full runtime when the subagent guard is absent", async () => {
		isolateXdgEnv();
		delete process.env[MAGIC_CONTEXT_PI_SUBAGENT_ENV];
		const registrations = createCountingPi();

		await magicContextPiExtension(registrations.pi);

		expect(registrations.events.length).toBeGreaterThan(0);
		expect(registrations.tools.length).toBeGreaterThan(0);
		expect(registrations.commands.length).toBeGreaterThan(0);
		expect(registrations.entryRenderers).toEqual([
			"magic-context-turn-refused",
			"ctx-status",
		]);
		expect(registrations.events).toContain("before_agent_start");
		expect(registrations.tools).toContain("ctx_search");
		expect(registrations.commands).toContain("ctx-status");
		// This path initializes and migrates a fresh SQLite database before registering
		// the complete extension. In a 2-CPU Bun 1.3.14 Linux container it took
		// 0.49-2.59s (0.38-0.74s for SQLite alone), while a loaded 2-core release runner
		// reached 7.67s. Keep enough headroom for that measured cold-start work.
	}, 15_000);
});
