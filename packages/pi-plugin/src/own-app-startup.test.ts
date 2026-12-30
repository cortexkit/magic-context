import { afterEach, beforeEach, expect, mock, spyOn, test } from "bun:test";
import { existsSync, mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { _resetHarnessForTesting } from "@magic-context/core/shared/harness";
import { createTestTempDir } from "@magic-context/core/shared/test-temp-dir";
import packageMetadata from "../package.json";
import { __setPiHarnessKindForTesting } from "./pi-harness-kind";

const marker = Symbol.for("cortexkit.standalone-plugins");
const stepsAside = Symbol.for("cortexkit.steps-aside/v1");
const globals = globalThis as Record<symbol, unknown>;
const keys = [
	"PI_CODING_AGENT_DIR",
	"XDG_CONFIG_HOME",
	"XDG_DATA_HOME",
	"MAGIC_CONTEXT_STORAGE_DIR",
	"MAGIC_CONTEXT_PI_SUBAGENT",
] as const;
let savedEnv: Array<string | undefined>;
let savedMarker: unknown;
let temp: ReturnType<typeof createTestTempDir>;
let registry: Map<string, unknown>;

beforeEach(() => {
	savedEnv = keys.map((key) => process.env[key]);
	savedMarker = globals[marker];
	registry = new Map();
	globals[marker] = registry;
	temp = createTestTempDir("own-app-pi-");
	for (const key of keys) process.env[key] = join(temp.dir, key);
	// This must not hide a move from a child that also loads the extension.
	process.env.MAGIC_CONTEXT_PI_SUBAGENT = "1";
	mkdirSync(process.env.PI_CODING_AGENT_DIR!);
});

afterEach(() => {
	for (const [i, key] of keys.entries()) {
		const value = savedEnv[i];
		if (value === undefined) delete process.env[key];
		else process.env[key] = value;
	}
	if (savedMarker === undefined) delete globals[marker];
	else globals[marker] = savedMarker;
	delete globals[stepsAside];
	__setPiHarnessKindForTesting(undefined);
	_resetHarnessForTesting();
	temp.cleanup();
});

function fixture(
	state: "moving" | "new_plugin",
	compaction: boolean,
	enabled = true,
) {
	const records = join(
		process.env.XDG_DATA_HOME!,
		"cortexkit",
		"setup",
		"own-apps",
	);
	mkdirSync(records, { recursive: true });
	const now = Date.now();
	writeFileSync(
		join(records, "pi.json"),
		JSON.stringify({
			schema: "ck.own-app/v1",
			app: "pi",
			state,
			parts: ["magic-context"],
			config_dirs: [process.env.PI_CODING_AGENT_DIR],
			since_ms: now,
			...(state === "moving" && { until_ms: now + 60_000 }),
		}),
	);
	const configHome = join(process.env.XDG_CONFIG_HOME!, "cortexkit");
	mkdirSync(configHome, { recursive: true });
	writeFileSync(
		join(configHome, "magic-context.jsonc"),
		JSON.stringify({
			enabled,
			compaction: { enabled: compaction },
			fail_closed_blocking: false,
		}),
	);
}

function fakePi() {
	const hooks = new Map<string, (_event: unknown, ctx: unknown) => unknown>();
	const registerTool = mock(() => {
		throw new Error("inactive plugin must not register tools");
	});
	const registerCommand = mock(() => {
		throw new Error("inactive plugin must not register commands");
	});
	const pi = {
		on: (name: string, handler: never) => hooks.set(name, handler),
		registerTool,
		registerCommand,
	} as unknown as ExtensionAPI;
	return { pi, hooks, registerTool, registerCommand };
}

test.each([
	["new_plugin", true],
	["moving", true],
	["moving", false],
] as const)("Pi %s with compaction=%s steps aside before child boot", async (state, compaction) => {
	fixture(state, compaction);
	__setPiHarnessKindForTesting("pi");
	const { default: extension } = await import(
		`./index.ts?own-app=${state}-${compaction}`
	);
	const { pi, hooks, registerTool, registerCommand } = fakePi();
	const timeout = spyOn(globalThis, "setTimeout");
	const interval = spyOn(globalThis, "setInterval");
	try {
		await extension(pi);
		expect(timeout).not.toHaveBeenCalled();
		expect(interval).not.toHaveBeenCalled();
	} finally {
		timeout.mockRestore();
		interval.mockRestore();
	}
	expect(registerTool).not.toHaveBeenCalled();
	expect(registerCommand).not.toHaveBeenCalled();
	expect(registry.has("magic-context")).toBe(false);
	// Only a plugin that is replaced tells the new one so, never one that waits.
	expect(globals[stepsAside]).toEqual(
		state === "new_plugin"
			? new Set(["@cortexkit/pi-magic-context"])
			: undefined,
	);
	expect(
		existsSync(join(process.env.MAGIC_CONTEXT_STORAGE_DIR!, "context.db")),
	).toBe(false);
	const notice =
		state === "moving"
			? "Setup is moving your data"
			: "The new CortexKit plugin does this now";
	const notify = mock(() => {});
	await hooks.get("session_start")?.({}, { hasUI: false });
	await hooks.get("session_start")?.({}, { hasUI: true, ui: { notify } });
	await hooks.get("session_start")?.({}, { hasUI: true, ui: { notify } });
	expect(notify).toHaveBeenCalledTimes(1);
	expect(notify).toHaveBeenCalledWith(
		expect.stringContaining(notice),
		"warning",
	);
	if (state === "moving" && compaction) {
		expect([...hooks.keys()].sort()).toEqual([
			"before_provider_request",
			"context",
			"session_before_compact",
			"session_start",
		]);
		const abort = mock(() => {});
		await hooks.get("context")?.({}, { abort });
		expect(abort).toHaveBeenCalledTimes(1);
		expect(await hooks.get("session_before_compact")?.({}, {})).toEqual({
			cancel: true,
		});
		expect(() =>
			JSON.stringify(hooks.get("before_provider_request")?.({}, {})),
		).toThrow(notice);
	} else {
		expect([...hooks.keys()]).toEqual(["session_start"]);
	}
});

test("Pi holds nothing back during the move for a plugin that is switched off", async () => {
	fixture("moving", true, false);
	__setPiHarnessKindForTesting("pi");
	const { default: extension } = await import("./index.ts?own-app=disabled");
	const { pi, hooks } = fakePi();
	await extension(pi);
	expect([...hooks.keys()]).toEqual(["session_start"]);
});

test("Oh My Pi ignores a valid Pi record even when both use the same config folder", async () => {
	fixture("moving", true);
	__setPiHarnessKindForTesting("omp");
	const { default: extension } = await import("./index.ts?own-app=omp");
	const { pi, hooks } = fakePi();
	await extension(pi);
	expect([...hooks.keys()]).toEqual([]);
	expect(registry.get("magic-context")).toEqual({
		version: packageMetadata.version,
	});
});

test.each([
	"new_plugin",
	"moving",
] as const)("Pi's explicit subagent and historian extensions also honor %s", async (state) => {
	fixture(state, true);
	__setPiHarnessKindForTesting("pi");
	const { default: lean } = await import("./subagent-entry");
	const { default: historian } = await import(
		"./historian-calibration-extension"
	);
	for (const extension of [lean, historian]) {
		const { pi, hooks, registerTool } = fakePi();
		extension(pi);
		await hooks.get("session_start")?.({}, { hasUI: false });
		expect(registerTool).not.toHaveBeenCalled();
		expect(
			existsSync(join(temp.dir, "MAGIC_CONTEXT_STORAGE_DIR", "context.db")),
		).toBe(false);
		expect([...hooks.keys()].sort()).toEqual(
			state === "moving"
				? [
						"before_provider_request",
						"context",
						"session_before_compact",
						"session_start",
					]
				: ["session_start"],
		);
	}
});
