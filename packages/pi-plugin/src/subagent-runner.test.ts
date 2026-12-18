import {
	afterEach,
	beforeEach,
	describe,
	expect,
	it,
	jest,
	mock,
	spyOn,
} from "bun:test";
import { EventEmitter, once } from "node:events";
import {
	existsSync,
	mkdirSync,
	readFileSync,
	realpathSync,
	rmSync,
	symlinkSync,
	writeFileSync,
} from "node:fs";
import { homedir, tmpdir } from "node:os";
import { basename, dirname, isAbsolute, join } from "node:path";
import { PassThrough } from "node:stream";
import {
	closeDatabase,
	openDatabase,
} from "@magic-context/core/features/magic-context/storage";
import {
	__resetSchemaFenceStateForTests,
	LATEST_SUPPORTED_VERSION,
} from "@magic-context/core/features/magic-context/storage-db";
import { getSubagentInvocations } from "@magic-context/core/features/magic-context/storage-subagent-invocations";
import { buildHistorianFailureNotice } from "@magic-context/core/hooks/magic-context/compartment-runner-validation";
import {
	_resetFreeTierNoticesForTesting,
	type FreeTierNotice,
	registerFreeTierNoticeSink,
} from "@magic-context/core/shared/free-tier-notice";
import * as loggerModule from "@magic-context/core/shared/logger";
import type { SubagentRunOptions } from "@magic-context/core/shared/subagent-runner";
import { __temperatureTest } from "@magic-context/core/shared/subagent-temperature";
import { createTestTempDirFromPath } from "../../plugin/src/shared/test-temp-dir";
import { calibrateHistorianProviderPayload } from "./historian-calibration-extension";
import {
	__setPiHarnessKindForTesting,
	resolvePiHarnessKind,
} from "./pi-harness-kind";
import {
	__test,
	configurePiSubagentHostTools,
	HIDDEN_CHILD_OUTPUT_CEILING,
	PiSubagentRunner,
} from "./subagent-runner";

const baseOptions: SubagentRunOptions = {
	agent: "historian",
	systemPrompt: "system guidance",
	userMessage: "summarize this session",
};
const TEST_SYSTEM_PROMPT_PATH = "/tmp/mc-pi-system-prompt.txt";
const COLLISION_STDERR =
	"Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message.";
const ISOLATED_RETRY_LOG_MESSAGE =
	"pi subagent: a loaded Pi extension started an agent turn before the child's prompt could run; retrying with an isolated extension set (user extensions disabled for this run)";
const ISOLATED_RETRY_MODEL_UNAVAILABLE_LOG_MESSAGE =
	"model unavailable in isolated retry: it is provided by a disabled extension; configure it through models.json or add a built-in/provider-configured fallback";
const ISOLATED_RETRY_SILENT_LOG_MESSAGE =
	"pi subagent: child exited successfully but emitted no protocol output (no agent_end, zero stdout); a loaded Pi extension likely broke print mode; retrying with an isolated extension set (user extensions disabled for this run)";
const OMP_ALLOWLISTABLE_TOOLS: Readonly<Record<string, true>> = {
	read: true,
	grep: true,
	glob: true,
	bash: true,
	edit: true,
	write: true,
};

beforeEach(() => {
	__setPiHarnessKindForTesting(undefined);
	__test.resetProviderFormCache();
});

afterEach(() => {
	jest.useRealTimers();
	__setPiHarnessKindForTesting(undefined);
	__test.resetHostToolState();
	closeDatabase();
	__resetSchemaFenceStateForTests();
});

type MockChild = ReturnType<typeof createMockChild>;

function createMockChild({ stdout = true, started = true } = {}) {
	const events = new EventEmitter();
	const stdinStream = new PassThrough();
	stdinStream.setEncoding("utf8");
	const stdoutStream = stdout ? new PassThrough() : null;
	const stderrStream = new PassThrough();
	const reading = Promise.withResolvers<void>();
	stdoutStream?.on("newListener", (event) => {
		if (event === "data") reading.resolve();
	});
	let stdinText = "";
	const stdinWaiters = new Map<string, () => void>();
	const stdinEnded = new Promise<void>((resolve) => {
		stdinStream.on("data", (chunk) => {
			stdinText += chunk;
			for (const [part, wake] of stdinWaiters) {
				if (!stdinText.includes(part)) continue;
				stdinWaiters.delete(part);
				wake();
			}
		});
		stdinStream.on("end", () => resolve());
	});
	let killed = false;
	let exitCode: number | null = null;
	let signalCode: NodeJS.Signals | null = null;
	const killSignals: Array<NodeJS.Signals | number | undefined> = [];

	const child = {
		pid: started ? 42 : undefined,
		stdin: stdinStream,
		stdout: stdoutStream,
		stderr: stderrStream,
		get killed() {
			return killed;
		},
		get exitCode() {
			return exitCode;
		},
		get signalCode() {
			return signalCode;
		},
		get stdinText() {
			return stdinText;
		},
		kill: mock((signal?: NodeJS.Signals | number) => {
			killSignals.push(signal);
			killed = true;
			return true;
		}),
		on: events.on.bind(events),
		once: events.once.bind(events),
		emitClose: (
			code: number | null = 0,
			signal: NodeJS.Signals | null = null,
		) => {
			exitCode = code;
			signalCode = signal;
			stdoutStream?.end();
			stderrStream.end();
			if (!stdinStream.writableEnded) stdinStream.end();
			setTimeout(() => events.emit("close", code, signal), 0);
		},
		emitExit: (
			code: number | null = 0,
			signal: NodeJS.Signals | null = null,
		) => {
			exitCode = code;
			signalCode = signal;
			if (!stdinStream.writableEnded) stdinStream.end();
			events.emit("exit", code, signal);
		},
		emitError: (error: Error) => events.emit("error", error),
		writeStdoutLine: (event: unknown) => {
			if (!stdoutStream) throw new Error("stdout disabled");
			stdoutStream.write(`${JSON.stringify(event)}\n`);
		},
		writeRawStdoutLine: (line: string) => {
			if (!stdoutStream) throw new Error("stdout disabled");
			stdoutStream.write(`${line}\n`);
		},
		writeStderr: (text: string) => {
			stderrStream.write(text);
		},
		waitForStdinEnd: () => stdinEnded,
		reading: reading.promise,
		waitForStdinText(part: string) {
			if (stdinText.includes(part)) return Promise.resolve();
			return new Promise<void>((resolve) => stdinWaiters.set(part, resolve));
		},
		killSignals,
	};

	return child;
}

async function awaitChildSignal(signal: Promise<void>, run: Promise<unknown>) {
	const event = await Promise.race([signal.then(() => "signal"), run]);
	expect(event).toBe("signal");
}

function runnerWith(
	childOrChildren: MockChild | MockChild[],
	{
		piBinary = "pi-test",
		invocation,
		platform,
		extraArgs,
		subagentExtensions,
		getHostToolNames,
	}: {
		piBinary?: string;
		invocation?: {
			command: string;
			prefixArgs: string[];
			targetHarness: "pi" | "omp";
			fallbackDiagnostic?: string;
		};
		platform?: NodeJS.Platform;
		extraArgs?: readonly string[];
		subagentExtensions?: readonly string[];
		getHostToolNames?: () => readonly string[] | undefined;
	} = {},
) {
	const remainingChildren = Array.isArray(childOrChildren)
		? [...childOrChildren]
		: null;
	const spawnImpl = mock(() => {
		if (remainingChildren === null) return childOrChildren as never;
		const nextChild = remainingChildren.shift();
		if (!nextChild) throw new Error("unexpected extra spawn");
		return nextChild as never;
	});
	const runner = new PiSubagentRunner({
		piBinary,
		invocation,
		platform,
		extraArgs,
		subagentExtensions,
		getHostToolNames,
		spawnImpl: spawnImpl as never,
	});
	return { runner, spawnImpl };
}

function buildArgsForTest(
	options: SubagentRunOptions,
	opts?: Parameters<typeof __test.buildArgs>[1],
) {
	return __test.buildArgs(options, {
		systemPromptPath: TEST_SYSTEM_PROMPT_PATH,
		ompToolConfigPath: "/tmp/omp-child-tools.yml",
		historianCalibrationEntryPath:
			(opts?.targetHarness ?? resolvePiHarnessKind()) === "omp"
				? "/tmp/historian-calibration.js"
				: null,
		...opts,
	});
}

function requirePromptPath(promptPath: string | undefined): string {
	if (!promptPath) throw new Error("expected system prompt path");
	return promptPath;
}

function agentEnd(messages: unknown[]) {
	return { type: "agent_end", messages };
}

function nextTick() {
	return new Promise((resolve) => setTimeout(resolve, 0));
}

describe("Pi and OMP child model registry lookup", () => {
	const model = "google/antigravity-gemini-3.8-flash";
	const mapped = "google-antigravity/antigravity-gemini-3.8-flash";
	const harnesses = ["pi", "omp"] as const;

	function modelRegistryRunner(
		harness: (typeof harnesses)[number],
		registered: readonly string[],
		beforeExit?: (child: MockChild) => void,
	) {
		const attempts: Array<{ ref: string; thinking: string | undefined }> = [];
		const runner = new PiSubagentRunner({
			invocation: { command: harness, prefixArgs: [], targetHarness: harness },
			spawnImpl: mock((_command: string, args: string[]) => {
				const ref = args[args.indexOf("--model") + 1];
				const thinking = args.indexOf("--thinking");
				attempts.push({
					ref,
					thinking: thinking === -1 ? undefined : args[thinking + 1],
				});
				const child = createMockChild();
				queueMicrotask(() => {
					if (registered.includes(ref)) {
						child.writeStdoutLine(
							agentEnd([
								{ role: "assistant", content: [{ type: "text", text: ref }] },
							]),
						);
						child.emitClose(0);
					} else {
						beforeExit?.(child);
						child.writeStderr(
							harness === "pi"
								? `Error: Model "${ref}" not found. Use --list-models to see available models.\n`
								: `\u001b[31mModel "${ref}" not found\u001b[39m\n`,
						);
						child.emitClose(1);
					}
				});
				return child;
			}) as never,
		});
		return { runner, attempts };
	}

	it.each(
		harnesses,
	)("resolves the literal Google provider on %s", async (harness) => {
		const { runner, attempts } = modelRegistryRunner(harness, [model]);
		for (let run = 0; run < 2; run += 1) {
			expect(await runner.run({ ...baseOptions, model })).toMatchObject({
				ok: true,
				assistantText: model,
			});
		}
		expect(attempts.map(({ ref }) => ref)).toEqual([
			mapped,
			model,
			mapped,
			model,
		]);
	});

	it.each(
		harnesses,
	)("preserves the native Google provider on %s", async (harness) => {
		const { runner, attempts } = modelRegistryRunner(harness, [mapped]);
		expect(await runner.run({ ...baseOptions, model })).toMatchObject({
			ok: true,
			assistantText: mapped,
		});
		expect(attempts.map(({ ref }) => ref)).toEqual([mapped]);
	});

	it.each(
		harnesses,
	)("prefers the native provider when both exist on %s", async (harness) => {
		const { runner, attempts } = modelRegistryRunner(harness, [model, mapped]);
		expect(await runner.run({ ...baseOptions, model })).toMatchObject({
			ok: true,
			assistantText: mapped,
		});
		expect(attempts.map(({ ref }) => ref)).toEqual([mapped]);
	});

	it.each(
		harnesses,
	)("resolves a configured fallback and keeps its thinking on %s", async (harness) => {
		const { runner, attempts } = modelRegistryRunner(harness, [model]);
		const primary = "test/unknown";
		expect(
			await runner.run({
				...baseOptions,
				agent: "magic-context-dreamer",
				model: primary,
				fallbackModels: [{ model, qualifier: "high" }],
			}),
		).toMatchObject({ ok: true, assistantText: model });
		expect(attempts).toEqual([
			{ ref: primary, thinking: undefined },
			{ ref: mapped, thinking: "high" },
			{ ref: model, thinking: "high" },
		]);
	});

	it("keeps the original startup error when neither spelling exists", async () => {
		const { runner, attempts } = modelRegistryRunner("pi", [
			"unrelated/antigravity-gemini-3.8-flash",
		]);
		expect(await runner.run({ ...baseOptions, model })).toMatchObject({
			ok: false,
			reason: "non_zero_exit",
			error: `pi exited (code=1, signal=null) without emitting agent_end. stderr: Error: Model "${mapped}" not found. Use --list-models to see available models.`,
		});
		expect(attempts.map(({ ref }) => ref)).toEqual([mapped, model]);
	});

	it("does not switch providers after the child has started its turn", async () => {
		const { runner, attempts } = modelRegistryRunner("pi", [model], (child) => {
			child.writeStdoutLine({ type: "agent_start" });
		});
		expect(await runner.run({ ...baseOptions, model })).toMatchObject({
			ok: false,
			reason: "non_zero_exit",
		});
		expect(attempts.map(({ ref }) => ref)).toEqual([mapped]);
	});
});

function writePiCliFixture(bin: string, useBinShim = false) {
	const root = createTestTempDirFromPath(join(tmpdir(), "mc-pi-cli-layout-"));
	const packageRoot = join(
		root,
		"node_modules",
		"@earendil-works",
		"pi-coding-agent",
	);
	const cliPath = join(packageRoot, bin);
	mkdirSync(packageRoot, { recursive: true });
	mkdirSync(dirname(cliPath), { recursive: true });
	writeFileSync(
		join(packageRoot, "package.json"),
		JSON.stringify({
			name: "@earendil-works/pi-coding-agent",
			bin: { pi: bin },
		}),
	);
	writeFileSync(cliPath, "#!/usr/bin/env node\n");
	if (!useBinShim) return { root, packageRoot, cliPath, entry: cliPath };

	const shim = join(root, "bin", "pi");
	mkdirSync(dirname(shim), { recursive: true });
	symlinkSync(cliPath, shim);
	return { root, packageRoot, cliPath, entry: shim };
}

// OMP (@oh-my-pi/pi-coding-agent) declares `bin: { omp: "dist/cli.js" }` and
// ships no `pi` bin. The resolver must accept the `omp` key so an OMP host
// without a standalone `pi` on PATH still spawns its own CLI instead of the
// bare `pi` fallback (which ENOENTs).
function writeOmpCliFixture(bin: string, useBinShim = false) {
	const root = createTestTempDirFromPath(join(tmpdir(), "mc-omp-cli-layout-"));
	const packageRoot = join(
		root,
		"node_modules",
		"@oh-my-pi",
		"pi-coding-agent",
	);
	const cliPath = join(packageRoot, bin);
	mkdirSync(packageRoot, { recursive: true });
	mkdirSync(dirname(cliPath), { recursive: true });
	writeFileSync(
		join(packageRoot, "package.json"),
		JSON.stringify({
			name: "@oh-my-pi/pi-coding-agent",
			bin: { omp: bin },
		}),
	);
	writeFileSync(cliPath, "#!/usr/bin/env node\n");
	if (!useBinShim) return { root, packageRoot, cliPath, entry: cliPath };

	const shim = join(root, "bin", "omp");
	mkdirSync(dirname(shim), { recursive: true });
	symlinkSync(cliPath, shim);
	return { root, packageRoot, cliPath, entry: shim };
}

const originalTestDataDir = process.env.MAGIC_CONTEXT_TEST_DATA_DIR;
const originalXdgDataHome = process.env.XDG_DATA_HOME;

function withHostPackageRoot<T>(root: string | undefined, fn: () => T): T {
	const saved = process.env.PI_PACKAGE_DIR;
	if (root === undefined) delete process.env.PI_PACKAGE_DIR;
	else process.env.PI_PACKAGE_DIR = root;
	try {
		return fn();
	} finally {
		if (saved === undefined) delete process.env.PI_PACKAGE_DIR;
		else process.env.PI_PACKAGE_DIR = saved;
	}
}

function spawnError(
	command: string,
	code: string,
	message = `spawn ${command} ${code}`,
) {
	return Object.assign(new Error(message), {
		code,
		syscall: `spawn ${command}`,
	});
}

describe("subagent-runner pure helpers", () => {
	it("extracts the last assistant text and status from mixed messages", () => {
		const result = __test.extractFinalAssistant([
			{ role: "assistant", content: [{ type: "text", text: "old" }] },
			{ role: "user", content: [{ type: "text", text: "prompt" }] },
			{
				role: "assistant",
				content: [
					{ type: "toolCall", id: "ignored" },
					{ type: "text", text: "hello " },
					{ type: "text", text: "world" },
				],
				stopReason: "stop",
				errorMessage: "ignored on success but preserved",
			},
		]);

		expect(result).toEqual({
			text: "hello world",
			stopReason: "stop",
			errorMessage: "ignored on success but preserved",
		});
	});

	it("returns null text when no assistant message exists", () => {
		expect(
			__test.extractFinalAssistant([{ role: "user", content: [] }, null]),
		).toEqual({
			text: null,
			stopReason: null,
			errorMessage: null,
		});
	});

	it.each([
		["legacy dist layout", "dist/cli.js"],
		["bundled dist layout", "dist/bundle/cli.js"],
	])("resolves the %s through package.json bin", (_label, bin) => {
		const fixture = writePiCliFixture(bin);
		try {
			const invocation = __test.resolvePiInvocation({
				execPath: "/runtime/node.exe",
				argv1: fixture.entry,
				platform: "win32",
				resolvePackageJson: () => null,
			});
			expect(invocation).toEqual({
				command: "/runtime/node.exe",
				prefixArgs: [realpathSync(fixture.cliPath)],
				targetHarness: "pi",
			});
			expect(__test.isPiCliScript(fixture.entry)).toBe(true);
		} finally {
			rmSync(fixture.root, { recursive: true, force: true });
		}
	});

	it("resolves a bundled CLI from the running module paths' package.json", () => {
		const fixture = writePiCliFixture("dist/bundle/cli.js");
		try {
			const invocation = __test.resolvePiInvocation({
				execPath: "/runtime/node",
				argv1: "/embedded-host/start.js",
				resolvePackageJson: () => join(fixture.packageRoot, "package.json"),
			});
			expect(invocation).toEqual({
				command: "/runtime/node",
				prefixArgs: [realpathSync(fixture.cliPath)],
				targetHarness: "pi",
			});
		} finally {
			rmSync(fixture.root, { recursive: true, force: true });
		}
	});

	it("uses Node for a bundled Pi CLI in an Electron extension host", () => {
		const fixture = writePiCliFixture("dist/bundle/cli.js");
		try {
			const invocation = __test.resolvePiInvocation({
				execPath: "/ide/code/code",
				argv1: "/ide/code/extensionHostProcess.js",
				resolvePackageJson: () => join(fixture.packageRoot, "package.json"),
			});
			expect(invocation).toEqual({
				command: "node",
				prefixArgs: [realpathSync(fixture.cliPath)],
				targetHarness: "pi",
			});
		} finally {
			rmSync(fixture.root, { recursive: true, force: true });
		}
	});

	it("falls back to PATH Pi instead of launching an Electron editor", () => {
		const invocation = __test.resolvePiInvocation({
			execPath: "/ide/code/code",
			argv1: "/ide/code/extensionHostProcess.js",
			platform: "linux",
			resolvePackageJson: () => null,
		});
		expect(invocation.command).toBe("pi");
		expect(invocation.prefixArgs).toEqual([]);
	});

	it.each([
		"pi",
		"omp",
	] as const)("keeps a packaged %s executable", (harness) => {
		const invocation = __test.resolvePiInvocation({
			execPath: `/standalone/${harness}`,
			argv1: "/$bunfs/root/cli.js",
			resolvePackageJson: () => null,
		});
		expect(invocation).toEqual({
			command: `/standalone/${harness}`,
			prefixArgs: [],
			targetHarness: harness,
			...(harness === "omp" && {
				ompExecutable: { path: "/standalone/omp" },
			}),
		});
	});

	it("keeps a renamed Bun-compiled Pi executable with a virtual entry", () => {
		const invocation = __test.resolvePiInvocation({
			execPath: "/standalone/custom-agent",
			argv1: "/$bunfs/root/cli.js",
			resolvePackageJson: () => null,
		});
		expect(invocation.command).toBe("/standalone/custom-agent");
		expect(invocation.prefixArgs).toEqual([]);
	});

	it("resolves a bin-shim symlink to the package-declared Pi CLI", () => {
		const fixture = writePiCliFixture("dist/bundle/cli.js", true);
		try {
			const invocation = __test.resolvePiInvocation({
				execPath: "/runtime/node",
				argv1: fixture.entry,
				resolvePackageJson: () => null,
			});
			expect(invocation).toEqual({
				command: "/runtime/node",
				prefixArgs: [realpathSync(fixture.cliPath)],
				targetHarness: "pi",
			});
		} finally {
			rmSync(fixture.root, { recursive: true, force: true });
		}
	});

	it("resolves the global OMP bin shim via bin.omp, never the bare pi fallback", () => {
		// npm installs `omp` as a symlink to the package's `bin.omp` entry. Follow
		// that real layout so the target harness comes from the resolved package,
		// not merely from an entry path whose basename happens to contain `omp`.
		const fixture = writeOmpCliFixture("dist/cli.js", true);
		try {
			const invocation = __test.resolvePiInvocation({
				execPath: "/runtime/node",
				argv1: fixture.entry,
				resolvePackageJson: () => null,
			});
			expect(invocation).toEqual({
				command: "/runtime/node",
				prefixArgs: [realpathSync(fixture.cliPath)],
				targetHarness: "omp",
			});
			expect(invocation.command).not.toBe("pi");
			expect(invocation.fallbackDiagnostic).toBeUndefined();
		} finally {
			rmSync(fixture.root, { recursive: true, force: true });
		}
	});

	it("uses OMP argv when the resolved binary is OMP despite a Pi host label", () => {
		const fixture = writeOmpCliFixture("dist/cli.js");
		try {
			__setPiHarnessKindForTesting("pi");
			const invocation = __test.resolvePiInvocation({
				execPath: "/runtime/node",
				argv1: fixture.entry,
				resolvePackageJson: () => null,
			});
			const args = buildArgsForTest(baseOptions, {
				targetHarness: invocation.targetHarness,
			});

			expect(args).toContain("--no-rules");
			expect(args).not.toContain("--no-prompt-templates");
			expect(args).not.toContain("--no-context-files");
		} finally {
			rmSync(fixture.root, { recursive: true, force: true });
		}
	});

	it("uses Pi argv when the resolved binary is Pi despite an OMP host label", () => {
		const fixture = writePiCliFixture("dist/cli.js");
		try {
			__setPiHarnessKindForTesting("omp");
			const invocation = __test.resolvePiInvocation({
				execPath: "/runtime/node",
				argv1: fixture.entry,
				resolvePackageJson: () => null,
			});
			const args = buildArgsForTest(baseOptions, {
				targetHarness: invocation.targetHarness,
			});

			expect(args).toContain("--no-prompt-templates");
			expect(args).toContain("--no-context-files");
			expect(args).not.toContain("--no-rules");
		} finally {
			rmSync(fixture.root, { recursive: true, force: true });
		}
	});

	it("keeps resolving a Pi host via bin.pi unchanged", () => {
		const fixture = writePiCliFixture("dist/cli.js");
		try {
			const invocation = __test.resolvePiInvocation({
				execPath: "/runtime/node",
				argv1: fixture.entry,
				resolvePackageJson: () => null,
			});
			expect(invocation).toEqual({
				command: "/runtime/node",
				prefixArgs: [realpathSync(fixture.cliPath)],
				targetHarness: "pi",
			});
		} finally {
			rmSync(fixture.root, { recursive: true, force: true });
		}
	});

	it("still resolves a string bin (no object map)", () => {
		const root = createTestTempDirFromPath(join(tmpdir(), "mc-pi-string-bin-"));
		const packageRoot = join(
			root,
			"node_modules",
			"@earendil-works",
			"pi-coding-agent",
		);
		const cliPath = join(packageRoot, "dist/cli.js");
		mkdirSync(dirname(cliPath), { recursive: true });
		writeFileSync(
			join(packageRoot, "package.json"),
			JSON.stringify({
				name: "@earendil-works/pi-coding-agent",
				bin: "dist/cli.js",
			}),
		);
		writeFileSync(cliPath, "#!/usr/bin/env node\n");
		try {
			const invocation = __test.resolvePiInvocation({
				execPath: "/runtime/node",
				argv1: cliPath,
				resolvePackageJson: () => null,
			});
			expect(invocation).toEqual({
				command: "/runtime/node",
				prefixArgs: [realpathSync(cliPath)],
				targetHarness: "pi",
			});
		} finally {
			rmSync(root, { recursive: true, force: true });
		}
	});

	it("falls through to the bare pi fallback when the manifest has neither bin.pi nor bin.omp", () => {
		const root = createTestTempDirFromPath(join(tmpdir(), "mc-pi-no-bin-"));
		const packageRoot = join(
			root,
			"node_modules",
			"@earendil-works",
			"pi-coding-agent",
		);
		const cliPath = join(packageRoot, "dist/cli.js");
		mkdirSync(dirname(cliPath), { recursive: true });
		writeFileSync(
			join(packageRoot, "package.json"),
			JSON.stringify({
				name: "@earendil-works/pi-coding-agent",
				bin: { other: "dist/cli.js" },
			}),
		);
		writeFileSync(cliPath, "#!/usr/bin/env node\n");
		try {
			const invocation = __test.resolvePiInvocation({
				execPath: "/runtime/node",
				argv1: cliPath,
				resolvePackageJson: () => null,
			});
			expect(invocation.command).toBe("pi");
			expect(invocation.fallbackDiagnostic).toContain("script-detection miss");
		} finally {
			rmSync(root, { recursive: true, force: true });
		}
	});

	it("falls back with a self-diagnosing miss when no Pi package resolves", () => {
		const invocation = __test.resolvePiInvocation({
			execPath: "/runtime/node",
			argv1: "/not-a-pi-host/cli.js",
			resolvePackageJson: () => null,
		});
		expect(invocation.command).toBe("pi");
		expect(invocation.fallbackDiagnostic).toContain(
			"script-detection miss on /not-a-pi-host/cli.js",
		);
	});

	it("rejects a package bin that escapes its package root", () => {
		const fixture = writePiCliFixture("../outside-cli.js");
		try {
			writeFileSync(
				join(fixture.root, "node_modules", "@earendil-works", "outside-cli.js"),
				"",
			);
			const invocation = __test.resolvePiInvocation({
				execPath: "/runtime/node",
				argv1: fixture.entry,
				resolvePackageJson: () => null,
			});
			expect(invocation.command).toBe("pi");
			expect(invocation.fallbackDiagnostic).toContain("outside-cli.js");
		} finally {
			rmSync(fixture.root, { recursive: true, force: true });
		}
	});

	it.each([
		[".EXE", "/Pi/pi.exe", "/Pi/pi.exe", []],
		[".CMD", "/Pi/pi.cmd", "cmd.exe", ["/d", "/s", "/c", "/Pi/pi.cmd"]],
		[
			".PS1",
			"/Pi/pi.ps1",
			"powershell.exe",
			["-NoLogo", "-NoProfile", "-NonInteractive", "-File", "/Pi/pi.ps1"],
		],
	])("uses the PATHEXT-resolved %s Pi command without shell:true", (extension, expectedPath, command, prefixArgs) => {
		const invocation = __test.resolvePiInvocation({
			execPath: "/runtime/node.exe",
			argv1: "/not-a-pi-host/cli.js",
			platform: "win32",
			env: { PATH: "/Pi", PATHEXT: extension },
			resolvePackageJson: () => null,
			fs: {
				existsSync: (path) => path === expectedPath,
				statSync: () => ({ isFile: () => true }),
			},
		});
		expect(invocation.command).toBe(command);
		expect(invocation.prefixArgs).toEqual(prefixArgs);
		expect(invocation.fallbackDiagnostic).toContain(
			`Windows PATHEXT resolved ${expectedPath}`,
		);
	});
	it("builds argv with the system prompt path and primary model, without the message", () => {
		expect(
			buildArgsForTest({
				...baseOptions,
				model: "anthropic/claude-sonnet",
			}),
		).toEqual([
			"--print",
			"--mode",
			"json",
			// `--no-session` keeps historian, dreamer, recomp, and compressor
			// child sessions out of `pi resume`
			// and the session picker (uses Pi's
			// SessionManager.inMemory()).
			"--no-session",
			"--no-skills",
			"--no-prompt-templates",
			"--no-context-files",
			"--no-tools",
			"--system-prompt",
			TEST_SYSTEM_PROMPT_PATH,
			"--model",
			"anthropic/claude-sonnet",
			// No --thinking flag: thinkingLevel not set in baseOptions,
			// so Pi's own resolution handles it (correct for Anthropic).
			// Users on providers like GitHub Copilot should set
			// historian.thinking_level in their Pi magic-context.jsonc.
		]);
	});

	it("loads the calibration and provenance extension for historian and dreamer requests", () => {
		const historian = buildArgsForTest(
			{ ...baseOptions, agent: "magic-context-historian" },
			{ historianCalibrationEntryPath: "/tmp/historian-calibration.js" },
		);
		expect(historian).toEqual(
			expect.arrayContaining(["--extension", "/tmp/historian-calibration.js"]),
		);
		const dreamer = buildArgsForTest(
			{ ...baseOptions, agent: "dreamer" },
			{ historianCalibrationEntryPath: "/tmp/historian-calibration.js" },
		);
		expect(dreamer).toContain("/tmp/historian-calibration.js");
	});

	it("passes the active entry thinking level through Pi's --thinking flag", () => {
		const args = buildArgsForTest({
			...baseOptions,
			model: "github-copilot/gpt-5",
			thinkingLevel: "high",
		});

		expect(args.slice(-4)).toEqual([
			"--model",
			"github-copilot/gpt-5",
			"--thinking",
			"high",
		]);
	});

	it("keeps extension discovery enabled so provider and AFT extensions can load", () => {
		const args = buildArgsForTest({
			...baseOptions,
			model: "google/antigravity-gemini-3.5-flash",
		});

		expect(args).not.toContain("--no-extensions");
		expect(args).toContain("--no-skills");
		expect(args).toContain("--no-prompt-templates");
	});

	it("isolated retry disables discovered extensions but keeps explicit --extension paths", () => {
		const args = buildArgsForTest(
			{
				...baseOptions,
				agent: "dreamer-retrospective",
				model: "anthropic/claude-sonnet",
			},
			{
				disableDiscoveredExtensions: true,
				subagentEntryPath: "/tmp/subagent-entry.js",
			},
		);

		expect(args).toEqual(
			expect.arrayContaining([
				"--no-extensions",
				"--extension",
				"/tmp/subagent-entry.js",
			]),
		);
	});

	it("uses the configured extension allowlist in order and resolves relative paths from Pi settings", () => {
		const args = buildArgsForTest(
			{ ...baseOptions, model: "anthropic/claude-sonnet" },
			{
				subagentExtensions: [
					"provider-package",
					"./extensions/provider.ts",
					"../shared/provider.ts",
				],
			},
		);

		const firstExtension = args.indexOf("--extension");
		expect(args.slice(firstExtension, firstExtension + 6)).toEqual([
			"--extension",
			join(homedir(), ".pi/agent/provider-package"),
			"--extension",
			join(homedir(), ".pi/agent/extensions/provider.ts"),
			"--extension",
			join(homedir(), ".pi/shared/provider.ts"),
		]);
		expect(args).toContain("--no-extensions");
	});

	it.each([
		"pi",
		"omp",
	] as const)("applies host extension-source and path rules for %s child sessions", (targetHarness) => {
		const previous = {
			agentDir: process.env.PI_CODING_AGENT_DIR,
			configDir: process.env.PI_CONFIG_DIR,
			ompProfile: process.env.OMP_PROFILE,
			piProfile: process.env.PI_PROFILE,
		};
		const agentDir =
			targetHarness === "omp"
				? "/tmp/omp-extension-entry-agent"
				: join(homedir(), ".pi", "agent");
		if (targetHarness === "omp") {
			process.env.PI_CODING_AGENT_DIR = agentDir;
			delete process.env.PI_CONFIG_DIR;
			delete process.env.OMP_PROFILE;
			delete process.env.PI_PROFILE;
		}

		const sourceEntries = [
			"npm:provider-package",
			"git:https://example.com/provider.git",
			"github:owner/provider",
			"http://example.com/provider.ts",
			"https://example.com/provider.ts",
			"ssh://git@example.com/provider.git",
			"builtin:provider",
		];
		const absoluteEntry = `${tmpdir()}/absolute/../provider.ts`;
		const entries = [
			...sourceEntries,
			"~/provider.ts",
			"file:///tmp/file-url-provider.ts",
			"./relative-provider.ts",
			absoluteEntry,
		];
		try {
			const args = buildArgsForTest(
				{ ...baseOptions, model: "anthropic/claude-sonnet" },
				{ targetHarness, subagentExtensions: entries },
			);
			const resolvedEntries: string[] = [];
			for (let index = 0; index < args.length; index += 1) {
				if (args[index] === "--extension") {
					const extension = args[index + 1];
					if (extension !== undefined) resolvedEntries.push(extension);
				}
			}
			const expectedSourceEntries =
				targetHarness === "pi"
					? sourceEntries
					: [
							...sourceEntries.slice(0, 1),
							...sourceEntries.slice(1).map((entry) => join(agentDir, entry)),
						];
			expect(resolvedEntries.slice(0, entries.length)).toEqual([
				...expectedSourceEntries,
				join(homedir(), "provider.ts"),
				"/tmp/file-url-provider.ts",
				join(agentDir, "relative-provider.ts"),
				absoluteEntry,
			]);
		} finally {
			for (const [key, value] of [
				["PI_CODING_AGENT_DIR", previous.agentDir],
				["PI_CONFIG_DIR", previous.configDir],
				["OMP_PROFILE", previous.ompProfile],
				["PI_PROFILE", previous.piProfile],
			] as const) {
				if (value === undefined) delete process.env[key];
				else process.env[key] = value;
			}
		}
	});

	it("keeps plain Pi relative allowlist entries rooted at the stock agent dir", () => {
		const previous = process.env.PI_CODING_AGENT_DIR;
		process.env.PI_CODING_AGENT_DIR = "/tmp/plain-pi-custom-agent";
		try {
			const args = buildArgsForTest(
				{ ...baseOptions, model: "anthropic/claude-sonnet" },
				{ subagentExtensions: ["provider-package"] },
			);
			const firstExtension = args.indexOf("--extension");
			expect(args.slice(firstExtension, firstExtension + 2)).toEqual([
				"--extension",
				join(homedir(), ".pi/agent/provider-package"),
			]);
		} finally {
			if (previous === undefined) delete process.env.PI_CODING_AGENT_DIR;
			else process.env.PI_CODING_AGENT_DIR = previous;
		}
	});

	it("uses PI_CODING_AGENT_DIR only for a positively identified OMP host", () => {
		__setPiHarnessKindForTesting("omp");
		const root = createTestTempDirFromPath(
			join(homedir(), ".mc-omp-host-test-"),
		);
		const previousAgentDir = process.env.PI_CODING_AGENT_DIR;
		const previousPackageDir = process.env.PI_PACKAGE_DIR;
		writeFileSync(
			join(root, "package.json"),
			JSON.stringify({ name: "@oh-my-pi/pi-coding-agent" }),
		);
		process.env.PI_PACKAGE_DIR = root;
		process.env.PI_CODING_AGENT_DIR = "/tmp/omp-profile/agent";
		try {
			const args = buildArgsForTest(
				{ ...baseOptions, model: "anthropic/claude-sonnet" },
				{ subagentExtensions: ["provider-package"] },
			);
			const firstExtension = args.indexOf("--extension");
			expect(args.slice(firstExtension, firstExtension + 2)).toEqual([
				"--extension",
				"/tmp/omp-profile/agent/provider-package",
			]);
		} finally {
			rmSync(root, { recursive: true, force: true });
			if (previousAgentDir === undefined)
				delete process.env.PI_CODING_AGENT_DIR;
			else process.env.PI_CODING_AGENT_DIR = previousAgentDir;
			if (previousPackageDir === undefined) delete process.env.PI_PACKAGE_DIR;
			else process.env.PI_PACKAGE_DIR = previousPackageDir;
		}
	});

	it("uses the OMP default agent dir when PI_CODING_AGENT_DIR is unset", () => {
		__setPiHarnessKindForTesting("omp");
		const root = createTestTempDirFromPath(
			join(homedir(), ".mc-omp-default-host-test-"),
		);
		const previous = {
			agentDir: process.env.PI_CODING_AGENT_DIR,
			packageDir: process.env.PI_PACKAGE_DIR,
			configDir: process.env.PI_CONFIG_DIR,
			ompProfile: process.env.OMP_PROFILE,
			piProfile: process.env.PI_PROFILE,
		};
		writeFileSync(
			join(root, "package.json"),
			JSON.stringify({ name: "@oh-my-pi/pi-coding-agent" }),
		);
		process.env.PI_PACKAGE_DIR = root;
		delete process.env.PI_CODING_AGENT_DIR;
		delete process.env.PI_CONFIG_DIR;
		delete process.env.OMP_PROFILE;
		delete process.env.PI_PROFILE;
		try {
			const args = buildArgsForTest(
				{ ...baseOptions, model: "anthropic/claude-sonnet" },
				{ subagentExtensions: ["provider-package"] },
			);
			const firstExtension = args.indexOf("--extension");
			expect(args.slice(firstExtension, firstExtension + 2)).toEqual([
				"--extension",
				join(homedir(), ".omp/agent/provider-package"),
			]);
		} finally {
			rmSync(root, { recursive: true, force: true });
			for (const [key, value] of [
				["PI_CODING_AGENT_DIR", previous.agentDir],
				["PI_PACKAGE_DIR", previous.packageDir],
				["PI_CONFIG_DIR", previous.configDir],
				["OMP_PROFILE", previous.ompProfile],
				["PI_PROFILE", previous.piProfile],
			] as const) {
				if (value === undefined) delete process.env[key];
				else process.env[key] = value;
			}
		}
	});

	it("gives a named OMP profile precedence over a stale agent-dir override", () => {
		__setPiHarnessKindForTesting("omp");
		const root = createTestTempDirFromPath(
			join(homedir(), ".mc-omp-profile-host-test-"),
		);
		const previous = {
			agentDir: process.env.PI_CODING_AGENT_DIR,
			packageDir: process.env.PI_PACKAGE_DIR,
			configDir: process.env.PI_CONFIG_DIR,
			ompProfile: process.env.OMP_PROFILE,
			piProfile: process.env.PI_PROFILE,
		};
		writeFileSync(
			join(root, "package.json"),
			JSON.stringify({ name: "@oh-my-pi/pi-coding-agent" }),
		);
		process.env.PI_PACKAGE_DIR = root;
		process.env.PI_CODING_AGENT_DIR = "/tmp/stale-omp-agent";
		process.env.PI_CONFIG_DIR = ".omp-test";
		process.env.OMP_PROFILE = "work";
		delete process.env.PI_PROFILE;
		try {
			const args = buildArgsForTest(
				{ ...baseOptions, model: "anthropic/claude-sonnet" },
				{ subagentExtensions: ["provider-package"] },
			);
			const firstExtension = args.indexOf("--extension");
			expect(args.slice(firstExtension, firstExtension + 2)).toEqual([
				"--extension",
				join(homedir(), ".omp-test/profiles/work/agent/provider-package"),
			]);
		} finally {
			rmSync(root, { recursive: true, force: true });
			for (const [key, value] of [
				["PI_CODING_AGENT_DIR", previous.agentDir],
				["PI_PACKAGE_DIR", previous.packageDir],
				["PI_CONFIG_DIR", previous.configDir],
				["OMP_PROFILE", previous.ompProfile],
				["PI_PROFILE", previous.piProfile],
			] as const) {
				if (value === undefined) delete process.env[key];
				else process.env[key] = value;
			}
		}
	});

	it("keeps the current all-extension argv shape when no allowlist is configured", () => {
		const args = buildArgsForTest({
			...baseOptions,
			model: "anthropic/claude-sonnet",
		});

		expect(args).not.toContain("--no-extensions");
		expect(args).not.toContain("--extension");
	});

	it("disables project context files so hidden subagents see only our prompt", () => {
		const args = buildArgsForTest({
			...baseOptions,
			model: "anthropic/claude-sonnet",
		});

		expect(args).toContain("--no-context-files");
		expect(args.indexOf("--no-context-files")).toBeLessThan(
			args.indexOf("--no-tools"),
		);
	});

	it("emits only OMP-supported startup flags and tool names on an OMP host", () => {
		__setPiHarnessKindForTesting("omp");
		const root = createTestTempDirFromPath(
			join(homedir(), ".mc-omp-argv-test-"),
		);
		const previousPackageDir = process.env.PI_PACKAGE_DIR;
		writeFileSync(
			join(root, "package.json"),
			JSON.stringify({ name: "@oh-my-pi/pi-coding-agent" }),
		);
		process.env.PI_PACKAGE_DIR = `~/${basename(root)}`;
		try {
			const historianArgs = buildArgsForTest({
				...baseOptions,
				agent: "historian",
			});
			expect(historianArgs).toContain("--no-rules");
			expect(historianArgs).not.toContain("--no-prompt-templates");
			expect(historianArgs).not.toContain("--no-context-files");
			expect(historianArgs).toContain("--tools=");
			expect(historianArgs).not.toContain("--no-tools");
			const allowlistFlag = historianArgs.indexOf(
				"--magic-context-tool-allowlist",
			);
			expect(allowlistFlag).toBeGreaterThan(-1);
			expect(historianArgs[allowlistFlag + 1]).toBe("[]");

			const dreamerArgs = buildArgsForTest({
				...baseOptions,
				agent: "dreamer",
			});
			expect(dreamerArgs).toContain("--tools=");
			expect(dreamerArgs).not.toContain("--no-tools");
			expect(dreamerArgs).not.toContain("--tools");
		} finally {
			rmSync(root, { recursive: true, force: true });
			if (previousPackageDir === undefined) delete process.env.PI_PACKAGE_DIR;
			else process.env.PI_PACKAGE_DIR = previousPackageDir;
		}
	});

	it("always includes --no-session so child sessions don't appear in pi resume", () => {
		// Pinned-down regression: the user-visible promise of magic-context
		// hidden subagents is that historian/dreamer runs never
		// pollute Pi's session list. If this assertion ever fails, the
		// child sessions WILL show up in `pi resume` again.
		const args = buildArgsForTest({
			...baseOptions,
			model: "anthropic/claude-sonnet",
		});
		expect(args).toContain("--no-session");
		// And before --system-prompt / --model so they're parsed in the
		// expected order alongside other startup-time flags.
		const noSessionIdx = args.indexOf("--no-session");
		const modelIdx = args.indexOf("--model");
		expect(noSessionIdx).toBeLessThan(modelIdx);
	});

	it("builds a single --model; runner handles fallback with fresh children", () => {
		const args = buildArgsForTest({
			...baseOptions,
			model: "anthropic/primary",
			fallbackModels: ["openai/fallback", "google/last"],
		});

		expect(args).toContain("--model");
		expect(args).not.toContain("--models");
		expect(args).toContain("anthropic/primary");
		expect(args).not.toContain("openai/fallback");
	});

	it("translates the canonical (OpenCode) provider to Pi's form at --model", () => {
		// Shared config stores canonical ids; Pi names two auth-plugin providers
		// differently. The spawned --model must carry Pi's form.
		expect(
			buildArgsForTest({ ...baseOptions, model: "openai/gpt-5.5" }),
		).toEqual(expect.arrayContaining(["--model", "openai-codex/gpt-5.5"]));
		expect(
			buildArgsForTest({
				...baseOptions,
				model: "google/antigravity-gemini-3.5-flash",
			}),
		).toEqual(
			expect.arrayContaining([
				"--model",
				"google-antigravity/antigravity-gemini-3.5-flash",
			]),
		);
		// Anthropic and other providers pass through unchanged.
		expect(
			buildArgsForTest({ ...baseOptions, model: "anthropic/claude-opus-4-8" }),
		).toEqual(expect.arrayContaining(["--model", "anthropic/claude-opus-4-8"]));
	});

	it("locks dreamer-retrospective to --tools ctx_search (no built-ins) and never --no-tools", () => {
		const args = buildArgsForTest({
			...baseOptions,
			agent: "dreamer-retrospective",
			model: "anthropic/claude-sonnet",
		});
		const idx = args.indexOf("--tools");
		expect(idx).toBeGreaterThan(-1);
		expect(args[idx + 1]).toBe("ctx_search");
		// --no-tools would disable EVERYTHING including ctx_search — must not appear.
		expect(args).not.toContain("--no-tools");
	});

	it("locks every historian variant to zero tools even with discovered extensions", () => {
		for (const agent of [
			"magic-context-historian",
			"historian",
			"historian-recomp",
			"historian-editor",
		]) {
			const args = buildArgsForTest({ ...baseOptions, agent });
			expect(args).toContain("--no-tools");
			expect(args).not.toContain("--tools");
			expect(args).not.toContain("--no-extensions");
			expect(__test.STRICT_TOOL_ALLOWLIST.get(agent)).toEqual([]);
		}
	});

	it("translates every strict Pi allow-list into valid OMP built-ins", () => {
		expect(
			__test.resolveHostToolAllowlist(["read", "grep", "find", "ls"], true),
		).toEqual(["read", "grep", "glob"]);
		expect(
			__test.resolveHostToolAllowlist(
				["read", "aft_search", "ctx_search"],
				true,
			),
		).toEqual(["read"]);
		expect(
			__test.resolveHostToolAllowlist(
				["read", "find", "ls", "aft_search"],
				false,
			),
		).toEqual(["read", "find", "ls", "aft_search"]);

		for (const [agent, tools] of __test.STRICT_TOOL_ALLOWLIST) {
			const resolved = __test.resolveHostToolAllowlist(tools, true);
			for (const tool of resolved) {
				expect(OMP_ALLOWLISTABLE_TOOLS[tool] === true, agent).toBe(true);
			}
			expect(new Set(resolved).size, agent).toBe(resolved.length);
		}
	});

	it("intersects OMP built-ins with the host registry when grep or glob is disabled", () => {
		const readOnlyTools = ["read", "grep", "find", "ls"];
		expect(
			__test.resolveHostToolAllowlist(readOnlyTools, true, ["read", "glob"]),
		).toEqual(["read", "glob"]);
		expect(
			__test.resolveHostToolAllowlist(readOnlyTools, true, ["read", "grep"]),
		).toEqual(["read", "grep"]);
		expect(
			__test.resolveHostToolAllowlist(readOnlyTools, false, [
				"read",
				"find",
				"ls",
			]),
		).toEqual(["read", "find", "ls"]);
		expect(__test.resolveHostToolAllowlist(readOnlyTools, true, [])).toEqual(
			[],
		);

		const args = buildArgsForTest(
			{ ...baseOptions, agent: "dreamer-memory-mapper" },
			{ targetHarness: "omp", hostToolNames: [] },
		);
		expect(args).toContain("--tools=");
		expect(args).not.toContain("--no-tools");
		expect(args).not.toContain("--tools");
	});

	it("locks base dreamer (curate) to the two memory tools, stripping all built-ins", () => {
		const args = buildArgsForTest({
			...baseOptions,
			agent: "dreamer",
			model: "anthropic/claude-sonnet",
		});
		const idx = args.indexOf("--tools");
		expect(idx).toBeGreaterThan(-1);
		expect(args[idx + 1]).toBe("ctx_memory,ctx_memory_list");
		expect(args).not.toContain("--no-tools");
		// No codebase/shell built-ins survive the allow-list. (The memory tools are
		// registered by the lean extension when a real bundle path is present; in
		// this dev/test env SUBAGENT_ENTRY_PATH is undefined so --extension and the
		// dreamer-actions flag are absent — the strict allow-list is independent.)
		const toolList = args[idx + 1];
		for (const denied of [
			"read",
			"grep",
			"find",
			"ls",
			"bash",
			"write",
			"edit",
		]) {
			expect(toolList).not.toContain(denied);
		}
	});

	it("locks magic-context-dreamer (Pi facade default) to the two memory tools", () => {
		const args = buildArgsForTest({
			...baseOptions,
			agent: "magic-context-dreamer",
			model: "anthropic/claude-sonnet",
		});
		const idx = args.indexOf("--tools");
		expect(idx).toBeGreaterThan(-1);
		expect(args[idx + 1]).toBe("ctx_memory,ctx_memory_list");
		expect(args).not.toContain("--no-tools");
		const toolList = args[idx + 1];
		for (const denied of [
			"read",
			"grep",
			"find",
			"ls",
			"bash",
			"write",
			"edit",
		]) {
			expect(toolList).not.toContain(denied);
		}
	});

	it("every DREAMER_ACTION_AGENTS member has a STRICT_TOOL_ALLOWLIST entry", () => {
		for (const agent of __test.DREAMER_ACTION_AGENTS) {
			expect(__test.STRICT_TOOL_ALLOWLIST.has(agent)).toBe(true);
		}
	});

	it("emits an explicit tool gate for every known Pi subagent agent", () => {
		for (const agent of __test.KNOWN_PI_SUBAGENT_AGENTS) {
			const args = buildArgsForTest({ ...baseOptions, agent });
			const hasTools = args.includes("--tools");
			const hasNoTools = args.includes("--no-tools");
			expect(__test.STRICT_TOOL_ALLOWLIST.has(agent)).toBe(true);
			expect(hasTools || hasNoTools).toBe(true);
			expect(hasTools && hasNoTools).toBe(false);
		}
	});

	it("fails closed to --no-tools for unknown agent ids", () => {
		const args = buildArgsForTest({ ...baseOptions, agent: "future-agent" });
		expect(args).toContain("--no-tools");
		expect(args).not.toContain("--tools");
	});

	it("selects exact OMP active tools without disabling discovered provider extensions", () => {
		for (const [agent, tools] of __test.STRICT_TOOL_ALLOWLIST) {
			const args = buildArgsForTest(
				{ ...baseOptions, agent },
				{ targetHarness: "omp" },
			);
			const index = args.indexOf("--magic-context-tool-allowlist");
			const expected = [
				...new Set(
					tools.map((tool) =>
						tool === "find" || tool === "ls" ? "glob" : tool,
					),
				),
			];
			expect(JSON.parse(args[index + 1])).toEqual(expected);
			expect(args).not.toContain("--no-extensions");
			expect(args).toContain("/tmp/historian-calibration.js");
		}
		const unknown = buildArgsForTest(
			{ ...baseOptions, agent: "future-check" },
			{ targetHarness: "omp" },
		);
		expect(unknown[unknown.indexOf("--magic-context-tool-allowlist") + 1]).toBe(
			"[]",
		);
		const filtered = buildArgsForTest(
			{ ...baseOptions, agent: "dreamer-primer-investigator" },
			{ targetHarness: "omp", hostToolNames: ["read"] },
		);
		expect(
			JSON.parse(
				filtered[filtered.indexOf("--magic-context-tool-allowlist") + 1],
			),
		).toEqual(["read", "aft_outline", "aft_zoom", "aft_search", "ctx_search"]);
	});

	it("refuses an OMP child without the startup tool boundary entry", () => {
		expect(() =>
			buildArgsForTest(baseOptions, {
				targetHarness: "omp",
				historianCalibrationEntryPath: null,
			}),
		).toThrow("tool-boundary startup extension");
	});

	it("refuses an OMP child without its private tool config overlay", () => {
		expect(() =>
			buildArgsForTest(baseOptions, {
				targetHarness: "omp",
				ompToolConfigPath: undefined,
			}),
		).toThrow("tool-boundary config overlay");
	});

	it("locks dreamer-docs to read-only file tools and optional AFT reads", () => {
		const args = buildArgsForTest({
			...baseOptions,
			agent: "dreamer-docs",
			model: "anthropic/claude-sonnet",
		});
		const idx = args.indexOf("--tools");
		expect(idx).toBeGreaterThan(-1);
		expect(args[idx + 1]).toBe(
			"read,grep,find,ls,aft_outline,aft_zoom,aft_search",
		);
		expect(args).not.toContain("--no-tools");
		// No shell, writing, memory tools or extension are available.
		expect(args[idx + 1]).not.toContain("ctx_memory");
		expect(args).not.toContain("--magic-context-dreamer-actions");
	});

	it("locks dreamer-reviewer to --no-tools (pure JSON reviewer, zero tools)", () => {
		const args = buildArgsForTest({
			...baseOptions,
			agent: "dreamer-reviewer",
			model: "anthropic/claude-sonnet",
		});
		expect(args).toContain("--no-tools");
		expect(args).not.toContain("--tools");
		expect(args).not.toContain("--magic-context-dreamer-actions");
	});

	it("locks dreamer-primer-investigator to read-only built-ins, AFT read tools, and ctx_search", () => {
		const args = buildArgsForTest({
			...baseOptions,
			agent: "dreamer-primer-investigator",
			model: "anthropic/claude-sonnet",
		});
		const idx = args.indexOf("--tools");
		expect(idx).toBeGreaterThan(-1);
		expect(args[idx + 1]).toBe(
			"read,grep,find,ls,aft_outline,aft_zoom,aft_search,ctx_search",
		);
		expect(args).not.toContain("--no-tools");
		// Source-safety + cache-neutrality: no write/edit/bash, and crucially no
		// ctx_memory (its mutations bump the project memory epoch → bust m[0]).
		const toolList = args[idx + 1];
		for (const denied of ["write", "edit", "bash", "ctx_memory", "ctx_note"]) {
			expect(toolList).not.toContain(denied);
		}
		// The lean extension loads (so ctx_search is registered to be gated), but
		// the dreamer-actions flag (which adds ctx_memory) must NOT be present.
		expect(args).not.toContain("--magic-context-dreamer-actions");
	});

	it("adds AFT read tools exactly to the intended Pi child allow-lists", () => {
		const toolListFor = (agent: string) => {
			const args = buildArgsForTest({ ...baseOptions, agent });
			const idx = args.indexOf("--tools");
			return idx >= 0 ? args[idx + 1].split(",") : [];
		};
		const aftReadSet = ["aft_outline", "aft_zoom", "aft_search"];

		for (const agent of [
			"dreamer-memory-mapper",
			"dreamer-primer-investigator",
			"dreamer-docs",
		]) {
			expect(toolListFor(agent)).toEqual(expect.arrayContaining(aftReadSet));
		}

		for (const agent of [
			"magic-context-historian",
			"historian",
			"historian-recomp",
			"historian-editor",
		]) {
			const tools = toolListFor(agent);
			expect(tools).toEqual([]);
		}

		for (const agent of [
			"dreamer",
			"magic-context-dreamer",
			"dreamer-classifier",
			"dreamer-reviewer",
			"smart-note-compiler",
			"dreamer-retrospective",
		]) {
			const tools = toolListFor(agent);
			expect(tools.some((tool) => tool.startsWith("aft_"))).toBe(false);
		}
	});

	it("parses JSON event lines and normalizes parse errors", () => {
		expect(__test.parsePiEventLine('{"type":"agent_start"}')).toEqual({
			ok: true,
			event: { type: "agent_start" },
		});

		const parsed = __test.parsePiEventLine("{not-json");
		expect(parsed.ok).toBe(false);
		if (!parsed.ok && "error" in parsed) {
			expect(parsed.error).toContain("failed to parse event");
			expect(parsed.error).toContain("line={not-json");
		} else {
			throw new Error("malformed JSON must be an error, not noise");
		}

		// Plain-text stdout from co-loaded extensions (issue #211:
		// "[Worker] Ready") is noise to skip, never a recorded error.
		const noise = __test.parsePiEventLine("[Worker] Ready");
		expect(noise.ok).toBe(false);
		if (!noise.ok) expect("noise" in noise).toBe(true);
	});

	// Issue #211: a co-loaded Pi extension printing "[Worker] Ready" to
	// stdout interleaved with the event stream and failed the whole run as
	// parse_failed even though the terminal message_end arrived intact.
	it("ignores non-JSON stdout noise from co-loaded extensions", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);

		const resultPromise = runner.run(baseOptions);
		child.writeRawStdoutLine("[Worker] Ready");
		child.writeStdoutLine({
			type: "message_end",
			message: {
				role: "assistant",
				content: [{ type: "text", text: "done" }],
				stopReason: "stop",
			},
		});
		child.writeRawStdoutLine("[Worker] Shutting down");
		child.emitClose(0);

		const result = await resultPromise;
		expect(result.ok).toBe(true);
		if (result.ok) {
			expect(result.assistantText).toBe("done");
		}
	});

	// Subagent extension entry loading. These tests verify the
	// runner's argv contract for loading Magic Context's lean subagent
	// extension (./subagent-entry.js) inside spawned Pi child processes.
	// The bundle is only present after `bun run build`; in unit tests
	// running source via Bun directly, the dev fallback (no --extension)
	// kicks in. Both shapes are valid and locked in.

	it("dev mode (no bundle): does NOT pass --extension flag, so ctx_* tools are unavailable", () => {
		// In dev mode (running .ts source), there's no dist/subagent-entry.js
		// next to subagent-runner.ts, so resolveSubagentEntryPath() returns
		// undefined and we skip the --extension flag. Discovered provider/AFT
		// extensions still load; only Magic Context's explicit ctx_* entry is absent.
		const args = buildArgsForTest({
			...baseOptions,
			agent: "historian",
			model: "anthropic/claude-sonnet",
		});
		// Neither --extension nor the legacy -x alias should appear when
		// the bundle isn't built (this test runs the source, not the
		// dist build). Pinning this is what lets us run unit tests
		// without a build step. -x was removed in Pi 0.71+ and now hard-fails.
		expect(args).not.toContain("--extension");
		expect(args).not.toContain("-x");
		expect(args).not.toContain("--magic-context-dreamer-actions");
	});

	it("does not set --magic-context-dreamer-actions for non-dreamer agents", () => {
		// Even if the bundle were present, only dreamer-equivalent agents should
		// receive ctx_memory in the child extension. Historian, compressor,
		// and recomp agents stay without the dreamer flag.
		for (const agent of ["historian", "compressor", "recomp"]) {
			const args = buildArgsForTest({
				...baseOptions,
				agent,
				model: "anthropic/claude-sonnet",
			});
			expect(args).not.toContain("--magic-context-dreamer-actions");
		}
	});
});

describe("PiSubagentRunner spawn lifecycle", () => {
	const complete = (child: MockChild) => {
		child.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "done" }],
					stopReason: "stop",
				},
			]),
		);
		child.emitClose();
		jest.advanceTimersByTime(0);
	};

	it("keeps the recorded first spawn by name byte-for-byte", async () => {
		jest.useFakeTimers({ doNotFake: ["setImmediate"] });
		openDatabase();
		const child = createMockChild();
		const { runner, spawnImpl } = runnerWith(child, {
			invocation: { command: "pi", prefixArgs: [], targetHarness: "pi" },
		});
		const saved = process.env;
		process.env = {
			...saved,
			PATH: "/recorded-host/bin:/usr/bin",
		};
		let pending: ReturnType<PiSubagentRunner["run"]>;
		try {
			pending = runner.run({ ...baseOptions, cwd: "/recorded/work" });
		} finally {
			process.env = saved;
		}
		complete(child);
		expect(await pending).toMatchObject({ ok: true, assistantText: "done" });
		expect(spawnImpl).toHaveBeenCalledTimes(1);
		const [command, args, options] = spawnImpl.mock.calls[0]! as unknown as [
			string,
			string[],
			{ env: Record<string, string | undefined> },
		];
		const promptPath = requirePromptPath(
			options.env.MAGIC_CONTEXT_SUBAGENT_PROMPT_FILE,
		);
		const inherited = new Set(Object.keys(saved));
		inherited.delete("PATH");
		const env = Object.entries(options.env).filter(([key, value]) => {
			return !inherited.has(key) || saved[key] !== value;
		});
		for (const key of inherited) {
			if (
				key.startsWith("MAGIC_CONTEXT_HISTORIAN_") ||
				key.startsWith("MAGIC_CONTEXT_SUBAGENT_") ||
				key === "MAGIC_CONTEXT_PI_SUBAGENT"
			)
				continue;
			expect(options.env[key]).toBe(saved[key]);
		}
		// The child's command, arguments and environment must stay exactly what
		// they were when the command is found by its name. Only inherited entries
		// and the random prompt filename are normalized; key order and undefined
		// slots matter.
		expect(
			JSON.stringify([
				command,
				args.map((value) => (value === promptPath ? "<prompt>" : value)),
				{
					...options,
					env: env.map(([key, value]) => [
						key,
						value === promptPath ? "<prompt>" : value,
					]),
				},
			]),
		).toBe(
			'["pi",["--print","--mode","json","--no-session","--no-skills","--no-prompt-templates","--no-context-files","--no-tools","--system-prompt","<prompt>"],{"windowsHide":true,"cwd":"/recorded/work","env":[["PATH","/recorded-host/bin:/usr/bin"],["MAGIC_CONTEXT_PI_SUBAGENT","1"],["MAGIC_CONTEXT_SUBAGENT_PROMPT_FILE","<prompt>"],["MAGIC_CONTEXT_HISTORIAN_CACHE_TAIL",null],["MAGIC_CONTEXT_SUBAGENT_BUDGET_GUARD_FILE",null],["MAGIC_CONTEXT_SUBAGENT_PROVENANCE_ONLY",null],["MAGIC_CONTEXT_SUBAGENT_OUTPUT_CEILING","32000"]],"stdio":["pipe","pipe","pipe"]}]',
		);
	});

	for (const command of ["pi", "omp"] as const) {
		it(`retries a missing ${command} with the loaded package CLI and completes`, async () => {
			jest.useFakeTimers({ doNotFake: ["setImmediate"] });
			const fixture =
				command === "pi"
					? writePiCliFixture("dist/bundle/cli.js")
					: writeOmpCliFixture("dist/cli.js");
			const missing = createMockChild({ started: false });
			const fallback = createMockChild();
			const { runner, spawnImpl } = runnerWith([missing, fallback], {
				invocation: { command, prefixArgs: [], targetHarness: command },
			});
			const pending = withHostPackageRoot(fixture.packageRoot, () => {
				const run = runner.run(baseOptions);
				missing.emitError(spawnError(command, "ENOENT"));
				return run;
			});
			try {
				if (
					(await Promise.race([fallback.waitForStdinEnd(), pending])) ===
					undefined
				) {
					expect(fallback.stdinText).toBe(baseOptions.userMessage);
					complete(fallback);
				}
				expect(await pending).toMatchObject({
					ok: true,
					assistantText: "done",
				});
				expect(spawnImpl).toHaveBeenCalledTimes(2);
				const [primary, retry] = spawnImpl.mock.calls as unknown as [
					[string, string[], unknown],
					[string, string[], unknown],
				];
				expect(retry).toEqual([
					process.execPath,
					[realpathSync(fixture.cliPath), ...primary[1]],
					primary[2],
				]);
			} finally {
				rmSync(fixture.root, { recursive: true, force: true });
			}
		});
	}

	it("names both failed attempts without changing the failure class or notice", async () => {
		const fixture = writePiCliFixture("dist/bundle/cli.js");
		const executable = realpathSync(fixture.cliPath);
		const missingRuntime = createMockChild({ started: false });
		const spawnImpl = mock((command: string) => {
			if (command === "pi")
				throw spawnError(command, "ENOENT", "private first spawn detail");
			queueMicrotask(() =>
				missingRuntime.emitError(
					spawnError(command, "ENOENT", "private retry spawn detail"),
				),
			);
			return missingRuntime;
		});
		const runner = new PiSubagentRunner({
			invocation: {
				command: "pi",
				prefixArgs: [],
				targetHarness: "pi",
				fallbackDiagnostic: "script-detection miss on SDK bootstrap",
			},
			spawnImpl: spawnImpl as never,
		});
		try {
			const result = await withHostPackageRoot(fixture.packageRoot, () =>
				runner.run(baseOptions),
			);
			expect(result).toMatchObject({
				ok: false,
				reason: "spawn_failed",
				error: `spawn pi ENOENT after script-detection miss on SDK bootstrap. "pi" was not found on PATH and the host's own launcher ${JSON.stringify(executable)} could not be started; put "pi" on PATH and restart the host.`,
			});
			if (result.ok) throw new Error("expected a spawn failure");
			expect(buildHistorianFailureNotice(1, result.error)).toBe(
				"## Magic Context\n\nHistory compression could not finish this turn. It will retry automatically. (MC-H01)",
			);
			expect(spawnImpl).toHaveBeenCalledTimes(2);
		} finally {
			rmSync(fixture.root, { recursive: true, force: true });
		}
	});

	it("does not retry a named spawn denied with EACCES", async () => {
		const fixture = writePiCliFixture("dist/bundle/cli.js");
		const refused = createMockChild({ started: false });
		const { runner, spawnImpl } = runnerWith([refused], { piBinary: "pi" });
		try {
			const pending = withHostPackageRoot(fixture.packageRoot, () => {
				const run = runner.run(baseOptions);
				refused.emitError(spawnError("pi", "EACCES"));
				return run;
			});
			expect(spawnImpl).toHaveBeenCalledTimes(1);
			expect(await pending).toMatchObject({
				ok: false,
				reason: "spawn_failed",
				error: "spawn pi EACCES",
			});
		} finally {
			rmSync(fixture.root, { recursive: true, force: true });
		}
	});

	it("does not retry a named child that exits 127", async () => {
		jest.useFakeTimers({ doNotFake: ["setImmediate"] });
		const fixture = writePiCliFixture("dist/bundle/cli.js");
		const child = createMockChild();
		const { runner, spawnImpl } = runnerWith([child], { piBinary: "pi" });
		try {
			const pending = withHostPackageRoot(fixture.packageRoot, () => {
				const run = runner.run(baseOptions);
				child.emitExit(127);
				child.emitClose(127);
				jest.advanceTimersByTime(0);
				return run;
			});
			expect(await pending).toMatchObject({
				ok: false,
				reason: "non_zero_exit",
			});
			expect(spawnImpl).toHaveBeenCalledTimes(1);
		} finally {
			rmSync(fixture.root, { recursive: true, force: true });
		}
	});

	it("keeps today's ENOENT when the host package is missing or belongs to the other harness", async () => {
		const otherHost = writeOmpCliFixture("dist/cli.js");
		try {
			for (const root of [undefined, otherHost.packageRoot]) {
				const missing = createMockChild({ started: false });
				const { runner, spawnImpl } = runnerWith([missing], { piBinary: "pi" });
				const pending = withHostPackageRoot(root, () => {
					const run = runner.run(baseOptions);
					missing.emitError(spawnError("pi", "ENOENT"));
					return run;
				});
				expect(spawnImpl).toHaveBeenCalledTimes(1);
				expect(await pending).toMatchObject({
					ok: false,
					reason: "spawn_failed",
					error: "spawn pi ENOENT",
				});
			}
		} finally {
			rmSync(otherHost.root, { recursive: true, force: true });
		}
	});

	for (const harness of ["omp", "pi"] as const) {
		for (const delivery of [
			"linux-stdin",
			"windows-stdin",
			"large-stdin",
		] as const) {
			it(`${harness} ${delivery} keeps transcript mentions literal only on OMP`, async () => {
				const child = createMockChild();
				const { runner, spawnImpl } = runnerWith(child, {
					invocation: {
						command: "host-test",
						prefixArgs: [],
						targetHarness: harness,
					},
					platform: delivery === "windows-stdin" ? "win32" : "linux",
				});
				const text = `see @skill://name @"some file" a@b.com${delivery === "large-stdin" ? " ".repeat(100_000) : ""}`;
				const pending = runner.run({ ...baseOptions, userMessage: text });
				await nextTick();
				const args = spawnImpl.mock.calls[0]?.[1] as unknown as string[];
				expect(args.join(" ")).not.toContain("see ");
				expect(child.stdinText).toBe(
					harness === "omp" ? text.replaceAll(" @", " \u2060@") : text,
				);
				const reply = {
					role: "assistant",
					content: [{ type: "text", text: "done" }],
					stopReason: "stop",
				};
				child.writeStdoutLine(agentEnd([reply]));
				child.emitClose();
				expect(await pending).toMatchObject({
					ok: true,
					assistantText: "done",
				});
			});
		}
	}

	it("keeps an OMP token-budget child on print mode with a neutralized prompt", async () => {
		const child = createMockChild();
		const { runner, spawnImpl } = runnerWith(child, {
			invocation: { command: "omp-test", prefixArgs: [], targetHarness: "omp" },
		});
		const pending = runner.run({
			...baseOptions,
			userMessage: "see @skill://name",
			tokenBudget: 1_000,
		});
		await nextTick();
		const args = spawnImpl.mock.calls[0]?.[1] as unknown as string[];
		expect(args).toContain("--print");
		expect(args).not.toContain("rpc");
		expect(args.join(" ")).not.toContain("@skill://name");
		expect(child.stdinText).toBe("see \u2060@skill://name");
		const configPath = args[args.indexOf("--config") + 1];
		expect(readFileSync(configPath, "utf8")).toBe(
			"tools:\n  xdev: false\nplan:\n  enabled: false\n  defaultOnStartup: false\n",
		);
		child.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "done" }],
					stopReason: "stop",
				},
			]),
		);
		child.emitClose();
		expect(await pending).toMatchObject({ ok: true, assistantText: "done" });
		expect(existsSync(configPath)).toBe(false);
	});

	it("restores OMP output before streaming or returning nested summary, facts and memory text", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child, {
			invocation: { command: "omp-test", prefixArgs: [], targetHarness: "omp" },
		});
		const events: unknown[] = [];
		const pending = runner.run({
			...baseOptions,
			onProgress: (event) => {
				if (event.type === "raw_event") events.push(event.event);
			},
		});
		await nextTick();
		const reply = {
			role: "assistant",
			content: [
				{
					type: "text",
					text: '{"summary":"\u2060@skill://name","facts":["\u2060@agent://foo"],"memory":"\u2060@proc://bg_1"}',
				},
			],
			stopReason: "stop",
		};
		// JSON escapes are decoded before restoration, not edited as raw bytes.
		child.writeRawStdoutLine(
			JSON.stringify(agentEnd([reply])).replaceAll("\u2060", "\\u2060"),
		);
		child.emitClose();
		expect(await pending).toMatchObject({
			ok: true,
			assistantText:
				'{"summary":"@skill://name","facts":["@agent://foo"],"memory":"@proc://bg_1"}',
		});
		expect(JSON.stringify(events)).not.toContain("\u2060");
	});

	it("leaves Pi output markers and unmarked OMP output byte-identical", () => {
		for (const harness of ["pi", "omp"] as const) {
			const text =
				harness === "pi"
					? "\u2060@skill://name"
					: "@skill://name a@b.com 中文\nunchanged";
			const event = agentEnd([
				{ role: "assistant", content: [{ type: "text", text }] },
			]);
			expect(__test.parsePiEventLine(JSON.stringify(event), harness)).toEqual({
				ok: true,
				event,
			});
		}
	});

	for (const targetHarness of ["pi", "omp"] as const) {
		it(`${targetHarness} records a refused model without an assistant reply`, async () => {
			__setPiHarnessKindForTesting(targetHarness);
			const child = createMockChild();
			const { runner } = runnerWith(child, {
				invocation: { command: targetHarness, prefixArgs: [], targetHarness },
			});
			const testDataDir = createTestTempDirFromPath(
				join(tmpdir(), `mc-${targetHarness}-model-refusal-`),
			);
			const previousTestDataDir = process.env.MAGIC_CONTEXT_TEST_DATA_DIR;
			const previousXdgDataHome = process.env.XDG_DATA_HOME;
			process.env.MAGIC_CONTEXT_TEST_DATA_DIR = testDataDir;
			process.env.XDG_DATA_HOME = testDataDir;
			closeDatabase();
			try {
				const model = "unknown-provider/model-not-installed";
				const suggestion = "unknown-provider/model-available";
				const resultPromise = runner.run({
					...baseOptions,
					model,
					accountingSessionId: `${targetHarness}-model-refusal`,
					accountingSubagent: "historian",
					accountingModelConfigKey: `historian.${targetHarness}.model`,
				});
				const errorMessage = `ProviderModelNotFoundError: Model not found: ${model}. Did you mean: ${suggestion}?`;
				const assistant = {
					role: "assistant",
					content: [],
					stopReason: "error",
					errorMessage,
				};
				child.writeStdoutLine({ type: "message_end", message: assistant });
				child.writeStdoutLine(agentEnd([assistant]));
				child.emitClose(0);

				await expect(resultPromise).resolves.toMatchObject({
					ok: false,
					reason: "no_assistant",
				});
				const db = openDatabase();
				if (!db) throw new Error("accounting test database did not open");
				const [row] = getSubagentInvocations(
					db,
					`${targetHarness}-model-refusal`,
				);
				expect(row).toMatchObject({
					harness: targetHarness,
					providerId: "unknown-provider",
					modelId: "model-not-installed",
					status: "empty",
				});
				expect(row?.error).toContain(
					`${targetHarness === "omp" ? "Oh My Pi" : "Pi"} refused the model`,
				);
				expect(row?.error).toContain(suggestion);
			} finally {
				closeDatabase();
				if (previousTestDataDir === undefined)
					delete process.env.MAGIC_CONTEXT_TEST_DATA_DIR;
				else process.env.MAGIC_CONTEXT_TEST_DATA_DIR = previousTestDataDir;
				if (previousXdgDataHome === undefined) delete process.env.XDG_DATA_HOME;
				else process.env.XDG_DATA_HOME = previousXdgDataHome;
				rmSync(testDataDir, { recursive: true, force: true });
			}
		});
	}

	it("records OMP usage and message provider for an unqualified model ref", async () => {
		__setPiHarnessKindForTesting("omp");
		const child = createMockChild();
		const { runner } = runnerWith(child, {
			invocation: { command: "omp", prefixArgs: [], targetHarness: "omp" },
		});
		const testDataDir = createTestTempDirFromPath(
			join(tmpdir(), "mc-pi-accounting-"),
		);
		const previousTestDataDir = process.env.MAGIC_CONTEXT_TEST_DATA_DIR;
		const previousXdgDataHome = process.env.XDG_DATA_HOME;
		process.env.MAGIC_CONTEXT_TEST_DATA_DIR = testDataDir;
		process.env.XDG_DATA_HOME = testDataDir;
		closeDatabase();
		try {
			const resultPromise = runner.run({
				...baseOptions,
				model: "gpt-6.1-sol",
				accountingSessionId: "omp-accounting-session",
				accountingSubagent: "historian",
			});
			child.writeStdoutLine({
				// Captured OMP 18.1.11 shape: usage lives on each assistant
				// message_end message, including intermediate tool turns.
				type: "message_end",
				message: {
					role: "assistant",
					content: [{ type: "toolCall", name: "read", id: "call-1" }],
					stopReason: "toolUse",
					usage: {
						input: 1_200,
						output: 80,
						cacheRead: 300,
						cacheWrite: 20,
						totalTokens: 1_600,
						reasoningTokens: 10,
						cost: { input: 0.01 },
					},
				},
			});
			child.writeStdoutLine({
				type: "message_end",
				message: {
					role: "assistant",
					providerID: "openai",
					modelID: "gpt-6.1-sol",
					content: [{ type: "text", text: "done" }],
					stopReason: "stop",
					usage: {
						input: 400,
						output: 30,
						cacheRead: 100,
						cacheWrite: 5,
						totalTokens: 535,
						reasoningTokens: 4,
						cost: { output: 0.02 },
					},
				},
			});
			child.emitClose(0);

			expect(await resultPromise).toMatchObject({
				ok: true,
				assistantText: "done",
			});
			const db = openDatabase();
			if (!db) throw new Error("accounting test database did not open");
			const [row] = getSubagentInvocations(db, "omp-accounting-session");
			expect(row).toMatchObject({
				harness: "omp",
				providerId: "openai",
				modelId: "gpt-6.1-sol",
				inputTokens: 1_600,
				outputTokens: 110,
				cacheReadTokens: 400,
				cacheWriteTokens: 25,
			});
		} finally {
			closeDatabase();
			if (previousTestDataDir === undefined)
				delete process.env.MAGIC_CONTEXT_TEST_DATA_DIR;
			else process.env.MAGIC_CONTEXT_TEST_DATA_DIR = previousTestDataDir;
			if (previousXdgDataHome === undefined) delete process.env.XDG_DATA_HOME;
			else process.env.XDG_DATA_HOME = previousXdgDataHome;
			rmSync(testDataDir, { recursive: true, force: true });
		}
	});

	it("keeps successful OMP invocation at zero tokens when stream omits usage", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child, {
			invocation: { command: "omp", prefixArgs: [], targetHarness: "omp" },
		});
		const testDataDir = createTestTempDirFromPath(
			join(tmpdir(), "mc-pi-accounting-empty-"),
		);
		const previousTestDataDir = process.env.MAGIC_CONTEXT_TEST_DATA_DIR;
		const previousXdgDataHome = process.env.XDG_DATA_HOME;
		process.env.MAGIC_CONTEXT_TEST_DATA_DIR = testDataDir;
		process.env.XDG_DATA_HOME = testDataDir;
		closeDatabase();
		try {
			const resultPromise = runner.run({
				...baseOptions,
				accountingSessionId: "omp-accounting-empty",
				accountingSubagent: "historian",
			});
			child.writeStdoutLine({
				type: "message_end",
				message: {
					role: "assistant",
					content: [{ type: "text", text: "done" }],
					stopReason: "stop",
				},
			});
			child.emitClose(0);

			expect(await resultPromise).toMatchObject({
				ok: true,
				assistantText: "done",
			});
			const db = openDatabase();
			if (!db) throw new Error("accounting test database did not open");
			const [row] = getSubagentInvocations(db, "omp-accounting-empty");
			expect(row).toMatchObject({
				inputTokens: 0,
				outputTokens: 0,
				cacheReadTokens: 0,
				cacheWriteTokens: 0,
			});
		} finally {
			closeDatabase();
			if (previousTestDataDir === undefined)
				delete process.env.MAGIC_CONTEXT_TEST_DATA_DIR;
			else process.env.MAGIC_CONTEXT_TEST_DATA_DIR = previousTestDataDir;
			if (previousXdgDataHome === undefined) delete process.env.XDG_DATA_HOME;
			else process.env.XDG_DATA_HOME = previousXdgDataHome;
			rmSync(testDataDir, { recursive: true, force: true });
		}
	});

	it("refuses to spawn known zero-tool agents without a system prompt", async () => {
		const spawnImpl = mock(() => {
			throw new Error("spawn must not be reached");
		});
		// Replace the runner's test seam with a throwing spawn so this assertion
		// proves the guard runs before any child process is created.
		const guardedRunner = new PiSubagentRunner({
			piBinary: "pi-test",
			spawnImpl: spawnImpl as never,
		});

		for (const agent of ["dreamer-classifier", "dreamer-reviewer"]) {
			const result = await guardedRunner.run({
				...baseOptions,
				agent,
				systemPrompt: "  \n\t",
			});
			expect(result).toEqual({
				ok: false,
				reason: "invalid_prompt",
				transient: true,
				error: `zero-tool Pi subagent "${agent}" requires a non-empty system prompt`,
				durationMs: expect.any(Number),
			});
		}
		expect(spawnImpl).not.toHaveBeenCalled();
	});

	it("surfaces the checked paths when the bare Pi fallback ENOENTs", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child, {
			invocation: {
				command: "pi",
				prefixArgs: [],
				targetHarness: "pi",
				fallbackDiagnostic:
					"script-detection miss on /host/cli.js, /host/node_modules/@earendil-works/pi-coding-agent/package.json",
			},
		});

		const resultPromise = runner.run(baseOptions);
		child.emitError(new Error("spawn pi ENOENT"));

		expect(await resultPromise).toEqual({
			ok: false,
			reason: "spawn_failed",
			error:
				"spawn pi ENOENT after script-detection miss on /host/cli.js, /host/node_modules/@earendil-works/pi-coding-agent/package.json",
			durationMs: expect.any(Number),
		});
	});

	it("treats a terminal stop turn as success even when drain SIGTERM closes the child", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);

		const resultPromise = runner.run(baseOptions);
		child.writeStdoutLine({
			type: "message_end",
			message: {
				role: "assistant",
				content: [{ type: "text", text: "looks done" }],
				stopReason: "stop",
			},
		});
		child.emitClose(null, "SIGTERM");

		expect(await resultPromise).toEqual({
			ok: true,
			assistantText: "looks done",
			toolCallCount: 0,
			durationMs: expect.any(Number),
			meta: { stderr: undefined },
		});
	});

	it.each([
		"pi",
		"omp",
	] as const)("preserves %s stop text without agent_end through drain SIGTERM and two aborted events", async (targetHarness) => {
		const child = createMockChild();
		const { runner } = runnerWith(child, {
			invocation: { command: targetHarness, prefixArgs: [], targetHarness },
		});
		const text = "s".repeat(6103);
		const timeline: string[] = [];
		const terminals: Array<{ stopReason?: string; textLength: number }> = [];
		// The shutdown events must come from the runner's actual drain signal,
		// not an independently scheduled close that could bypass the timer.
		child.kill.mockImplementation((signal) => {
			timeline.push(String(signal));
			for (let i = 0; i < 2; i++) {
				child.writeStdoutLine({
					type: "message_end",
					message: {
						role: "assistant",
						content: [],
						stopReason: "aborted",
						errorMessage: "Cloud Code Assist API error (400)",
					},
				});
			}
			child.emitClose(null, "SIGTERM");
			return true;
		});
		const resultPromise = runner.run({
			...baseOptions,
			timeoutMs: 10_000,
			onProgress: (event) => {
				if (event.type === "terminal") terminals.push(event);
				if (event.type === "raw_event" && event.eventType === "message_end") {
					const message = (event.event as { message: { stopReason: string } })
						.message;
					timeline.push(message.stopReason);
				}
			},
		});
		child.writeStdoutLine({
			type: "message_end",
			message: {
				role: "assistant",
				content: [{ type: "text", text }],
				stopReason: "stop",
			},
		});

		expect(await resultPromise).toMatchObject({
			ok: true,
			assistantText: text,
		});
		expect(timeline).toEqual(["stop", "SIGTERM", "aborted", "aborted"]);
		expect(terminals).toEqual([
			expect.objectContaining({ stopReason: "stop", textLength: 6103 }),
		]);
	}, 15_000);

	it.each([
		"message_end",
		"agent_end",
	] as const)("preserves a drained stop result against a later aborted %s", async (eventType) => {
		const child = createMockChild();
		const { runner } = runnerWith(child);
		const resultPromise = runner.run(baseOptions);
		child.writeStdoutLine({
			type: "message_end",
			message: {
				role: "assistant",
				content: [{ type: "text", text: "completed summary" }],
				stopReason: "stop",
			},
		});
		const aborted = {
			role: "assistant",
			content: [{ type: "text", text: "shutdown partial" }],
			stopReason: "aborted",
			errorMessage: "stale error",
		};
		child.writeStdoutLine(
			eventType === "agent_end"
				? agentEnd([aborted])
				: { type: "message_end", message: aborted },
		);
		child.emitClose(null, "SIGTERM");
		expect(await resultPromise).toMatchObject({
			ok: true,
			assistantText: "completed summary",
		});
	});

	it("drains a standalone agent_end and preserves its terminal text", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);
		child.kill.mockImplementation((signal) => {
			expect(signal).toBe("SIGTERM");
			child.writeStdoutLine(
				agentEnd([{ role: "assistant", content: [], stopReason: "aborted" }]),
			);
			child.emitClose(null, "SIGTERM");
			return true;
		});
		const resultPromise = runner.run({ ...baseOptions, timeoutMs: 10_000 });
		child.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "agent_end summary" }],
					stopReason: "stop",
				},
			]),
		);
		expect(await resultPromise).toMatchObject({
			ok: true,
			assistantText: "agent_end summary",
		});
	}, 15_000);

	it.each([
		"auto_retry_start",
		"agent_end",
	] as const)("allows a new successful attempt after %s resets terminal capture", async (retryType) => {
		for (const stopReason of ["error", "stop"]) {
			const child = createMockChild();
			const { runner } = runnerWith(child);
			const resultPromise = runner.run(baseOptions);
			const first = {
				role: "assistant",
				content: [{ type: "text", text: "first attempt" }],
				stopReason,
			};
			child.writeStdoutLine({ type: "message_end", message: first });
			child.writeStdoutLine(
				retryType === "agent_end"
					? { ...agentEnd([first]), willRetry: true }
					: { type: "auto_retry_start" },
			);
			child.writeStdoutLine({
				type: "message_end",
				message: {
					role: "assistant",
					content: [{ type: "text", text: "second attempt" }],
					stopReason: "stop",
				},
			});
			child.emitClose(0);
			expect(await resultPromise).toMatchObject({
				ok: true,
				assistantText: "second attempt",
			});
		}
	});

	it("preserves length as truncated rather than a shutdown abort", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);
		const resultPromise = runner.run(baseOptions);
		child.writeStdoutLine({
			type: "message_end",
			message: {
				role: "assistant",
				content: [{ type: "text", text: "partial summary" }],
				stopReason: "length",
			},
		});
		child.writeStdoutLine({
			type: "message_end",
			message: { role: "assistant", content: [], stopReason: "aborted" },
		});
		child.emitClose(null, "SIGTERM");
		expect(await resultPromise).toMatchObject({
			ok: false,
			reason: "truncated",
			error: expect.stringContaining(
				'pi assistant stopped with reason "length"',
			),
		});
	});

	it.each([
		"error",
		"aborted",
	] as const)("still fails when the first terminal is an empty %s", async (stopReason) => {
		const child = createMockChild();
		const { runner } = runnerWith(child);
		const resultPromise = runner.run(baseOptions);
		child.writeStdoutLine({
			type: "message_end",
			message: {
				role: "assistant",
				content: [],
				stopReason,
				errorMessage: "provider failed",
			},
		});
		child.emitClose(0);
		expect(await resultPromise).toMatchObject({
			ok: false,
			reason: "no_assistant",
			error:
				"pi assistant produced empty text (provider error: provider failed)",
		});
	});

	it("does not preserve agent_end text with a pending tool call", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);
		const resultPromise = runner.run(baseOptions);
		child.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [
						{ type: "text", text: "still investigating" },
						{ type: "toolCall", id: "read-1", name: "read", arguments: {} },
					],
					stopReason: "stop",
				},
			]),
		);
		child.writeStdoutLine({
			type: "message_end",
			message: {
				role: "assistant",
				content: [{ type: "text", text: "provider failure" }],
				stopReason: "error",
			},
		});
		child.emitClose(0);
		expect(await resultPromise).toMatchObject({
			ok: false,
			reason: "model_failed",
		});
	});

	it("counts toolCall content parts from assistant message_end into toolCallCount", async () => {
		// This count tracks attempted calls, not results, so it comes from the
		// assistant's transcript parts rather than tool execution events.
		const child = createMockChild();
		const { runner } = runnerWith(child);

		const resultPromise = runner.run(baseOptions);
		// Two intermediate tool-calling assistant turns (one toolCall part each).
		child.writeStdoutLine({
			type: "message_end",
			message: {
				role: "assistant",
				content: [{ type: "toolCall", toolName: "read", toolCallId: "c1" }],
				stopReason: "toolUse",
			},
		});
		// A toolResult message_end (role: "tool") must NOT be counted.
		child.writeStdoutLine({
			type: "message_end",
			message: {
				role: "tool",
				content: [{ type: "toolResult", text: "read ok" }],
			},
		});
		child.writeStdoutLine({
			type: "message_end",
			message: {
				role: "assistant",
				content: [{ type: "toolCall", toolName: "grep", toolCallId: "c2" }],
				stopReason: "toolUse",
			},
		});
		// Terminal assistant turn: text only, no toolCall → not counted.
		child.writeStdoutLine({
			type: "message_end",
			message: {
				role: "assistant",
				content: [{ type: "text", text: "grounded answer" }],
				stopReason: "stop",
			},
		});
		child.emitClose(0);

		const result = await resultPromise;
		expect(result.ok).toBe(true);
		if (result.ok) expect(result.toolCallCount).toBe(2);
	});

	it("accepts a tool-only dreamer run after a completed ctx_memory result", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);

		const resultPromise = runner.run({ ...baseOptions, agent: "dreamer" });
		child.writeStdoutLine({
			type: "message_end",
			message: {
				role: "assistant",
				content: [
					{
						type: "toolCall",
						id: "curate-1",
						name: "ctx_memory",
						arguments: { action: "archive" },
					},
				],
				stopReason: "toolUse",
			},
		});
		child.writeStdoutLine({
			type: "message_end",
			message: {
				role: "toolResult",
				toolCallId: "curate-1",
				toolName: "ctx_memory",
				content: [{ type: "text", text: "Archived memory." }],
				isError: false,
			},
		});
		child.emitClose(0);

		expect(await resultPromise).toEqual({
			ok: true,
			assistantText: "",
			toolCallCount: 1,
			completedToolCalls: [
				{ name: "ctx_memory", arguments: { action: "archive" } },
			],
			durationMs: expect.any(Number),
			meta: { stderr: undefined },
		});
	});

	it("retains only the primer investigator's completed read results", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);
		const result = runner.run({
			...baseOptions,
			agent: "dreamer-primer-investigator",
		});
		const calls = ["failed", "pending", "image-only"].map((id) => ({
			type: "toolCall",
			id,
			name: "read",
			arguments: { path: `${id}.png` },
		}));
		for (const message of [
			{ role: "assistant", content: calls, stopReason: "toolUse" },
			{
				role: "toolResult",
				toolCallId: "failed",
				toolName: "read",
				isError: true,
				content: [{ type: "text", text: "Permission denied" }],
			},
			{
				role: "toolResult",
				toolCallId: "image-only",
				toolName: "read",
				isError: false,
				content: [{ type: "image", data: "eA==", mimeType: "image/png" }],
			},
			{
				role: "assistant",
				content: [{ type: "text", text: '{"answer":"Found it."}' }],
				stopReason: "stop",
			},
		])
			child.writeStdoutLine({ type: "message_end", message });
		child.emitClose(0);
		expect(await result).toMatchObject({
			ok: true,
			toolCallCount: 3,
			completedToolCalls: [
				{ name: "read", arguments: { path: "image-only.png" } },
			],
		});
	});

	it("preserves Pi curate call IDs, text, errors and missing results without capturing other tools", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);
		const resultPromise = runner.run({
			...baseOptions,
			agent: "dreamer",
			accountingTask: "curate",
		});
		const calls = ["refused", "error", "pending", "read-other"].map((id) => ({
			type: "toolCall",
			id,
			name: id === "read-other" ? "read" : "ctx_memory",
			arguments: { action: "archive", ids: [1] },
		}));
		const refusal =
			"Skipped archive for memory [ID: 1]: curate safety refusal (missing-active-same-category-successor); refused=1.";
		const messages = [
			{ role: "assistant", content: calls, stopReason: "toolUse" },
			...[
				{ id: "refused", name: "ctx_memory", text: refusal, isError: false },
				{ id: "error", name: "ctx_memory", text: "tool failed", isError: true },
				{
					id: "read-other",
					name: "read",
					text: "file contents",
					isError: false,
				},
			].map(({ id, name, text, isError }) => ({
				role: "toolResult",
				toolCallId: id,
				toolName: name,
				content: [{ type: "text", text }],
				isError,
			})),
		];
		for (const message of messages)
			child.writeStdoutLine({ type: "message_end", message });
		child.emitClose(0);
		expect(await resultPromise).toMatchObject({
			ok: true,
			assistantText: "",
			toolCallCount: 4,
			curateMemoryToolCalls: [
				{
					id: "refused",
					name: "ctx_memory",
					arguments: calls[0]?.arguments,
					status: "completed",
					output: refusal,
				},
				{
					id: "error",
					name: "ctx_memory",
					arguments: calls[1]?.arguments,
					status: "error",
					output: "tool failed",
				},
				{
					id: "pending",
					name: "ctx_memory",
					arguments: calls[2]?.arguments,
					status: "pending",
				},
			],
		});
	});

	it("rejects a tool-only dreamer run when ctx_memory returned an error", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);

		const resultPromise = runner.run({ ...baseOptions, agent: "dreamer" });
		child.writeStdoutLine({
			type: "message_end",
			message: {
				role: "assistant",
				content: [
					{
						type: "toolCall",
						id: "curate-error",
						name: "ctx_memory",
						arguments: { action: "archive" },
					},
				],
				stopReason: "toolUse",
			},
		});
		child.writeStdoutLine({
			type: "message_end",
			message: {
				role: "toolResult",
				toolCallId: "curate-error",
				toolName: "ctx_memory",
				content: [{ type: "text", text: "Archive rejected." }],
				isError: true,
			},
		});
		child.emitClose(0);

		const result = await resultPromise;
		expect(result.ok).toBe(false);
		if (!result.ok) expect(result.reason).toBe("no_assistant");
	});

	it("only gives registered historian children the per-call cache-marker flag", async () => {
		const previous = process.env.MAGIC_CONTEXT_HISTORIAN_CACHE_TAIL;
		process.env.MAGIC_CONTEXT_HISTORIAN_CACHE_TAIL = "skip";
		try {
			for (const [agent, accountingSubagent, cacheTail, expected] of [
				["historian", "historian", "skip", "skip"],
				["historian", "historian", "write", "write"],
				["historian", "historian_editor", "skip", undefined],
				["magic-context-dreamer", "dreamer", "skip", undefined],
				["historian", "historian", undefined, undefined],
			] as const) {
				const child = createMockChild();
				const { runner, spawnImpl } = runnerWith(child);
				const resultPromise = runner.run({
					...baseOptions,
					agent,
					accountingSubagent,
					cacheTail,
				});
				child.writeStdoutLine(
					agentEnd([
						{
							role: "assistant",
							content: [{ type: "text", text: "done" }],
							stopReason: "stop",
						},
					]),
				);
				child.emitClose(0);
				await resultPromise;
				const env = spawnImpl.mock.calls[0]?.[2]?.env as NodeJS.ProcessEnv;
				expect(env.MAGIC_CONTEXT_HISTORIAN_CACHE_TAIL).toBe(expected);
			}
		} finally {
			if (previous === undefined)
				delete process.env.MAGIC_CONTEXT_HISTORIAN_CACHE_TAIL;
			else process.env.MAGIC_CONTEXT_HISTORIAN_CACHE_TAIL = previous;
		}
	});

	it("forces Auto-QA off only in OMP child processes", async () => {
		const previous = process.env.PI_AUTO_QA;
		process.env.PI_AUTO_QA = "1";
		try {
			for (const targetHarness of ["omp", "pi"] as const) {
				const child = createMockChild();
				const { runner, spawnImpl } = runnerWith(child, {
					invocation: { command: targetHarness, prefixArgs: [], targetHarness },
				});
				const resultPromise = runner.run(baseOptions);
				await nextTick();
				child.writeStdoutLine(
					agentEnd([
						{
							role: "assistant",
							content: [{ type: "text", text: "done" }],
							stopReason: "stop",
						},
					]),
				);
				child.emitClose(0);
				expect((await resultPromise).ok).toBe(true);
				const env = spawnImpl.mock.calls[0]?.[2]?.env as NodeJS.ProcessEnv;
				expect(env.PI_AUTO_QA).toBe(targetHarness === "omp" ? "0" : "1");
				expect(process.env.PI_AUTO_QA).toBe("1");
			}
		} finally {
			if (previous === undefined) delete process.env.PI_AUTO_QA;
			else process.env.PI_AUTO_QA = previous;
		}
	});

	it("spawns pi, parses stdout, trims assistant text, and captures stderr", async () => {
		const child = createMockChild();
		const { runner, spawnImpl } = runnerWith(child, { piBinary: "custom-pi" });

		const resultPromise = runner.run({
			...baseOptions,
			model: "anthropic/claude-sonnet",
			cwd: "/tmp/project",
			temperature: 0.1,
			maxOutputTokens: 32_000,
		});
		child.writeStderr("warning from pi");
		child.writeStdoutLine({ type: "session", id: "s1" });
		child.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "  final answer  " }],
					stopReason: "stop",
				},
			]),
		);
		child.emitClose(0);

		const result = await resultPromise;

		expect(spawnImpl).toHaveBeenCalledWith(
			"custom-pi",
			expect.arrayContaining(["--model", "anthropic/claude-sonnet"]),
			expect.objectContaining({
				cwd: "/tmp/project",
				env: expect.objectContaining({
					MAGIC_CONTEXT_PI_SUBAGENT: "1",
					MAGIC_CONTEXT_HISTORIAN_TEMPERATURE: "0.1",
					MAGIC_CONTEXT_HISTORIAN_MAX_OUTPUT_TOKENS: "32000",
					PATH: process.env.PATH,
				}),
				stdio: ["pipe", "pipe", "pipe"],
			}),
		);
		expect(result).toEqual({
			ok: true,
			assistantText: "final answer",
			toolCallCount: 0,
			durationMs: expect.any(Number),
			meta: { stderr: "warning from pi" },
		});
	});

	it("caps the output tokens a Pi dreamer child sends to its provider", async () => {
		const { default: extension } = await import(
			"./historian-calibration-extension"
		);
		// Run the runner for a dreamer child, then load the child extension with
		// exactly the environment that child receives and replay a provider request.
		const providerRequest = async (maxOutputTokens?: number) => {
			const child = createMockChild();
			const { runner, spawnImpl } = runnerWith(child);
			const resultPromise = runner.run({
				...baseOptions,
				agent: "magic-context-dreamer",
				...(maxOutputTokens === undefined ? {} : { maxOutputTokens }),
			});
			child.writeStdoutLine(
				agentEnd([
					{
						role: "assistant",
						content: [{ type: "text", text: "<verify></verify>" }],
						stopReason: "stop",
					},
				]),
			);
			child.emitClose(0);
			await resultPromise;
			const childEnv = (
				spawnImpl.mock.calls[0] as unknown as [
					string,
					string[],
					{ env: Record<string, string | undefined> },
				]
			)[2].env;
			const keys = [
				"MAGIC_CONTEXT_SUBAGENT_PROVENANCE_ONLY",
				"MAGIC_CONTEXT_HISTORIAN_TEMPERATURE",
				"MAGIC_CONTEXT_HISTORIAN_MAX_OUTPUT_TOKENS",
				"MAGIC_CONTEXT_SUBAGENT_OUTPUT_CEILING",
			];
			const previous = keys.map((key) => process.env[key]);
			const previousPromptFile = process.env.MAGIC_CONTEXT_SUBAGENT_PROMPT_FILE;
			const hooks = new Map<string, (event: { payload: unknown }) => unknown>();
			try {
				for (const key of keys) {
					if (childEnv[key] === undefined) delete process.env[key];
					else process.env[key] = childEnv[key];
				}
				// The runner has already removed its prompt file; provenance
				// observation is not under test here.
				delete process.env.MAGIC_CONTEXT_SUBAGENT_PROMPT_FILE;
				extension({
					registerFlag: () => {},
					on: (
						name: string,
						handler: (event: { payload: unknown }) => unknown,
					) => hooks.set(name, handler),
				} as never);
			} finally {
				keys.forEach((key, index) => {
					if (previous[index] === undefined) delete process.env[key];
					else process.env[key] = previous[index];
				});
				if (previousPromptFile === undefined)
					delete process.env.MAGIC_CONTEXT_SUBAGENT_PROMPT_FILE;
				else
					process.env.MAGIC_CONTEXT_SUBAGENT_PROMPT_FILE = previousPromptFile;
			}
			expect(childEnv.MAGIC_CONTEXT_SUBAGENT_PROVENANCE_ONLY).toBe("1");
			// Pi's request for a 1M-window OpenRouter model with no cap: the
			// model's output limit, clamped only by the context window.
			return hooks.get("before_provider_request")?.({
				payload: {
					model: "meta/muse-spark",
					max_tokens: 936_066,
					temperature: 0.7,
				},
			});
		};

		expect(await providerRequest()).toEqual({
			model: "meta/muse-spark",
			max_tokens: HIDDEN_CHILD_OUTPUT_CEILING,
			temperature: 0.7,
		});
		expect(HIDDEN_CHILD_OUTPUT_CEILING).toBe(32_000);
		// A configured dreamer.maxTokens is sent exactly, and dreamer sampling
		// is never recalibrated.
		expect(await providerRequest(4_096)).toEqual({
			model: "meta/muse-spark",
			max_tokens: 4_096,
			temperature: 0.7,
		});
	});

	it("keeps a multibyte stderr character intact when it spans two chunks", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);
		const progressChunks: string[] = [];

		const resultPromise = runner.run({
			...baseOptions,
			onProgress: (event) => {
				if (event.type === "stderr") progressChunks.push(event.chunk);
			},
		});
		// "é" is 0xC3 0xA9 in UTF-8; a pipe may deliver the two bytes apart.
		const bytes = Buffer.from("café — failed\n", "utf8");
		child.stderr.write(bytes.subarray(0, 4));
		child.stderr.write(bytes.subarray(4));
		child.emitClose(1);

		const result = await resultPromise;

		expect(result.ok).toBe(false);
		expect(result.meta?.stderr).toBe("café — failed\n");
		expect(progressChunks.join("")).toBe("café — failed\n");
	});

	it("preserves an explicit zero historian temperature in the child environment", async () => {
		const child = createMockChild();
		const { runner, spawnImpl } = runnerWith(child, { piBinary: "custom-pi" });
		const resultPromise = runner.run({
			...baseOptions,
			model: "test/historian",
			temperature: 0,
		});
		child.writeStdoutLine({ type: "session", id: "s1" });
		child.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "ok" }],
					stopReason: "stop",
				},
			]),
		);
		child.emitClose(0);
		await resultPromise;

		const [, , spawnOptions] = (spawnImpl.mock.calls as unknown[][])[0] as [
			string,
			string[],
			{ env: NodeJS.ProcessEnv },
		];
		expect(spawnOptions.env.MAGIC_CONTEXT_HISTORIAN_TEMPERATURE).toBe("0");
	});

	it.each([
		undefined,
		"0.8",
	])("omits historian temperature from the spawned child environment when unspecified (inherited %s)", async (inherited) => {
		const previousTemperature = process.env.MAGIC_CONTEXT_HISTORIAN_TEMPERATURE;
		if (inherited === undefined)
			delete process.env.MAGIC_CONTEXT_HISTORIAN_TEMPERATURE;
		else process.env.MAGIC_CONTEXT_HISTORIAN_TEMPERATURE = inherited;
		try {
			const child = createMockChild();
			const { runner, spawnImpl } = runnerWith(child, {
				piBinary: "custom-pi",
			});
			const resultPromise = runner.run({
				...baseOptions,
				model: "test/historian",
			});
			child.writeStdoutLine({ type: "session", id: "s1" });
			child.writeStdoutLine(
				agentEnd([
					{
						role: "assistant",
						content: [{ type: "text", text: "ok" }],
						stopReason: "stop",
					},
				]),
			);
			child.emitClose(0);
			await resultPromise;

			const [, , spawnOptions] = (spawnImpl.mock.calls as unknown[][])[0] as [
				string,
				string[],
				{ env: NodeJS.ProcessEnv },
			];
			expect(spawnOptions.env).not.toHaveProperty(
				"MAGIC_CONTEXT_HISTORIAN_TEMPERATURE",
			);
		} finally {
			if (previousTemperature === undefined)
				delete process.env.MAGIC_CONTEXT_HISTORIAN_TEMPERATURE;
			else
				process.env.MAGIC_CONTEXT_HISTORIAN_TEMPERATURE = previousTemperature;
		}
	});

	it("with no piBinary override, spawns the host runtime + cli.js (Windows-safe, #177)", async () => {
		// Default resolution must NOT spawn a bare "pi" (which ENOENTs on Windows
		// because npm installs a pi.cmd shim, not a literal pi). It re-invokes the
		// exact host CLI: process.execPath + process.argv[1], with no shell.
		const root = createTestTempDirFromPath(join(tmpdir(), "mc-pi-cli-"));
		const distDir = join(
			root,
			"node_modules",
			"@earendil-works",
			"pi-coding-agent",
			"dist",
		);
		const cliPath = join(distDir, "cli.js");
		mkdirSync(distDir, { recursive: true });
		writeFileSync(
			join(dirname(distDir), "package.json"),
			JSON.stringify({
				name: "@earendil-works/pi-coding-agent",
				bin: { pi: "dist/cli.js" },
			}),
		);
		writeFileSync(cliPath, "");
		const previousScript = process.argv[1];
		process.argv[1] = cliPath;
		try {
			const child = createMockChild();
			const spawnImpl = mock(() => child as never);
			const runner = new PiSubagentRunner({ spawnImpl: spawnImpl as never });

			const resultPromise = runner.run(baseOptions);
			child.writeStdoutLine({ type: "session", id: "s1" });
			child.writeStdoutLine(
				agentEnd([
					{
						role: "assistant",
						content: [{ type: "text", text: "ok" }],
						stopReason: "stop",
					},
				]),
			);
			child.emitClose(0);
			await resultPromise;

			const [command, spawnArgs, opts] = (
				spawnImpl.mock.calls as unknown[][]
			)[0] as [string, string[], { shell?: boolean }];
			expect(command).toBe(process.execPath);
			expect(spawnArgs[0]).toBe(realpathSync(cliPath));
			// Crucially, never a bare "pi".
			expect(command).not.toBe("pi");
			expect(opts.shell).toBeFalsy();
		} finally {
			if (previousScript === undefined) delete process.argv[1];
			else process.argv[1] = previousScript;
			rmSync(root, { recursive: true, force: true });
		}
	});

	it("with no piBinary override, does not re-run an embedded host", async () => {
		// The Bun test file stands in for pi-web's Next.js argv[1].
		const child = createMockChild();
		const spawnImpl = mock(() => child as never);
		const { PiSubagentRunner } = await import("./subagent-runner");
		const runner = new PiSubagentRunner({ spawnImpl: spawnImpl as never });

		const resultPromise = runner.run(baseOptions);
		child.writeStdoutLine({ type: "session", id: "s1" });
		child.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "ok" }],
					stopReason: "stop",
				},
			]),
		);
		child.emitClose(0);
		await resultPromise;

		expect(spawnImpl).toHaveBeenCalledTimes(1);
		const [command, spawnArgs, opts] = (
			spawnImpl.mock.calls as unknown[][]
		)[0] as [string, string[], { shell?: boolean }];
		expect(spawnArgs[0]).not.toBe(process.argv[1]);
		expect(spawnArgs).toContain("--no-session");
		expect(command.length).toBeGreaterThan(0);
		// Never spawned through a shell (no cmd.exe in the path = no arg-escaping
		// or injection on the untrusted prompt/task text).
		expect(opts.shell).toBeFalsy();
	});

	it("returns model_failed promptly for live terminal error stopReason", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);

		const resultPromise = runner.run({ ...baseOptions, timeoutMs: 60_000 });
		child.writeStdoutLine({
			type: "message_end",
			message: {
				role: "assistant",
				content: [{ type: "text", text: "partial" }],
				stopReason: "error",
				errorMessage: "provider exploded",
			},
		});
		child.emitClose(null, "SIGTERM");

		expect(await resultPromise).toEqual({
			ok: false,
			reason: "model_failed",
			error: "provider exploded",
			durationMs: expect.any(Number),
			meta: { stderr: undefined },
		});
	});

	it("returns model_failed when the final assistant stopReason is error", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);

		const resultPromise = runner.run(baseOptions);
		child.writeStderr("provider failed");
		child.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "partial" }],
					stopReason: "error",
					errorMessage: "model overloaded",
				},
			]),
		);
		child.emitClose(0);

		expect(await resultPromise).toEqual({
			ok: false,
			reason: "model_failed",
			error: "model overloaded",
			durationMs: expect.any(Number),
			meta: { stderr: "provider failed" },
		});
	});

	it("returns model_failed when the final assistant stopReason is aborted", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);

		const resultPromise = runner.run(baseOptions);
		child.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "partial" }],
					stopReason: "aborted",
				},
			]),
		);
		child.emitClose(0);

		expect(await resultPromise).toEqual({
			ok: false,
			reason: "model_failed",
			error: 'pi assistant stopped with reason "aborted"',
			durationMs: expect.any(Number),
			meta: { stderr: undefined },
		});
	});

	it("returns truncated when the final assistant stopReason is length", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);

		const resultPromise = runner.run({ ...baseOptions, maxOutputTokens: 32 });
		child.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "partial" }],
					usage: { input: 5, output: 32, cacheRead: 0, cacheWrite: 1 },
					stopReason: "length",
				},
			]),
		);
		child.emitClose(0);

		expect(await resultPromise).toEqual({
			ok: false,
			reason: "truncated",
			error:
				'pi assistant stopped with reason "length"; tokens={"input":5,"output":32,"reasoning":null,"cache_read":0,"cache_write":1,"max_tokens":32,"finish_reason":"length"}',
			durationMs: expect.any(Number),
			meta: { stderr: undefined },
		});
	});

	it("returns spawn_failed when spawn throws synchronously", async () => {
		const spawnImpl = mock(() => {
			throw new Error("ENOENT pi");
		});
		const runner = new PiSubagentRunner({
			piBinary: "pi-test",
			spawnImpl: spawnImpl as never,
		});

		expect(await runner.run(baseOptions)).toEqual({
			ok: false,
			reason: "spawn_failed",
			error: "ENOENT pi",
			durationMs: expect.any(Number),
		});
	});

	it("writes the system prompt to a temp file path and removes it after success", async () => {
		const child = createMockChild();
		let promptPath: string | undefined;
		const spawnImpl = mock((_command: string, args: string[]) => {
			const promptFlagIndex = args.indexOf("--system-prompt");
			expect(promptFlagIndex).toBeGreaterThan(-1);
			promptPath = args[promptFlagIndex + 1];
			const systemPromptPath = requirePromptPath(promptPath);
			expect(systemPromptPath).not.toBe(baseOptions.systemPrompt);
			expect(isAbsolute(systemPromptPath)).toBe(true);
			expect(existsSync(systemPromptPath)).toBe(true);
			expect(readFileSync(systemPromptPath, "utf8")).toBe(
				baseOptions.systemPrompt,
			);
			return child as never;
		});
		const runner = new PiSubagentRunner({
			piBinary: "pi-test",
			spawnImpl: spawnImpl as never,
		});

		const resultPromise = runner.run({
			...baseOptions,
			model: "anthropic/claude-sonnet",
		});
		child.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "ok" }],
					stopReason: "stop",
				},
			]),
		);
		child.emitClose(0);

		expect(await resultPromise).toEqual({
			ok: true,
			assistantText: "ok",
			toolCallCount: 0,
			durationMs: expect.any(Number),
			meta: { stderr: undefined },
		});
		const systemPromptPath = requirePromptPath(promptPath);
		expect(existsSync(systemPromptPath)).toBe(false);
	});

	it("removes the temp system prompt file when spawn throws", async () => {
		let promptPath: string | undefined;
		const spawnImpl = mock((_command: string, args: string[]) => {
			const promptFlagIndex = args.indexOf("--system-prompt");
			expect(promptFlagIndex).toBeGreaterThan(-1);
			promptPath = args[promptFlagIndex + 1];
			expect(existsSync(requirePromptPath(promptPath))).toBe(true);
			throw new Error("ENOENT pi");
		});
		const runner = new PiSubagentRunner({
			piBinary: "pi-test",
			spawnImpl: spawnImpl as never,
		});

		expect(await runner.run(baseOptions)).toEqual({
			ok: false,
			reason: "spawn_failed",
			error: "ENOENT pi",
			durationMs: expect.any(Number),
		});
		const systemPromptPath = requirePromptPath(promptPath);
		expect(existsSync(systemPromptPath)).toBe(false);
	});

	it("pipes small win32 user messages through stdin instead of argv", async () => {
		const child = createMockChild();
		const { runner, spawnImpl } = runnerWith(child, { platform: "win32" });
		const userMessage = "small win32 prompt";

		const resultPromise = runner.run({
			...baseOptions,
			model: "anthropic/claude-sonnet",
			userMessage,
		});
		await child.waitForStdinEnd();

		const spawnArgs = spawnImpl.mock.calls[0]?.[1] as string[] | undefined;
		const spawnOptions = spawnImpl.mock.calls[0]?.[2] as
			| { stdio?: [string, string, string] }
			| undefined;
		expect(spawnArgs).not.toContain(userMessage);
		expect(child.stdinText).toBe(userMessage);
		expect(spawnOptions?.stdio).toEqual(["pipe", "pipe", "pipe"]);

		child.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "done" }],
					stopReason: "stop",
				},
			]),
		);
		child.emitClose(0);
		await resultPromise;
	});

	it("keeps win32 argv well under the CreateProcess limit with a large system prompt", async () => {
		const child = createMockChild();
		const { runner, spawnImpl } = runnerWith(child, { platform: "win32" });
		const systemPrompt = "h".repeat(60 * 1024);

		const resultPromise = runner.run({
			...baseOptions,
			model: "anthropic/claude-sonnet",
			systemPrompt,
			userMessage: "hi",
		});
		await child.waitForStdinEnd();

		const spawnArgs = spawnImpl.mock.calls[0]?.[1] as string[] | undefined;
		expect(spawnArgs).toBeDefined();
		expect(spawnArgs?.join(" ").length ?? 0).toBeLessThan(32_767);
		expect(spawnArgs).not.toContain(systemPrompt);
		expect(spawnArgs).not.toContain("hi");

		child.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "done" }],
					stopReason: "stop",
				},
			]),
		);
		child.emitClose(0);
		await resultPromise;
	});

	for (const pipe of ["stdout", "stderr"] as const) {
		it(`startup failure on ${pipe} overrides a successful terminal turn and exit zero`, async () => {
			const child = createMockChild();
			const { runner, spawnImpl } = runnerWith(child);
			const resultPromise = runner.run(baseOptions);
			const event = {
				type: "magic_context_startup_error",
				error: "storage open failed: fixture",
			};
			if (pipe === "stdout") child.writeStdoutLine(event);
			else {
				const line = `${JSON.stringify(event)}\n`;
				child.writeStderr(line.slice(0, 13));
				child.writeStderr(line.slice(13));
			}
			child.writeStdoutLine(
				agentEnd([
					{
						role: "assistant",
						content: [{ type: "text", text: "not a valid success" }],
						stopReason: "stop",
					},
				]),
			);
			child.emitClose(0);
			const result = await resultPromise;
			expect(result.ok).toBe(false);
			if (!result.ok) {
				expect(result.reason).toBe("spawn_failed");
				expect(result.error).toBe("storage open failed: fixture");
			}
			expect(spawnImpl).toHaveBeenCalledTimes(1);
			expect(child.killSignals).toContain("SIGTERM");
		});
	}

	it("returns spawn_failed when the child emits an error", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);

		const resultPromise = runner.run(baseOptions);
		child.emitError(new Error("permission denied"));

		expect(await resultPromise).toEqual({
			ok: false,
			reason: "spawn_failed",
			error: "permission denied",
			durationMs: expect.any(Number),
		});
	});

	it("returns parse_failed for malformed stdout without agent_end", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);

		const resultPromise = runner.run(baseOptions);
		child.writeStderr("bad json emitted");
		child.writeRawStdoutLine("{not-json");
		child.emitClose(0);

		const result = await resultPromise;

		expect(result.ok).toBe(false);
		if (!result.ok) {
			expect(result.reason).toBe("parse_failed");
			expect(result.error).toContain("failed to parse event");
			expect(result.meta).toEqual({
				stderr: "bad json emitted",
				exitCode: 0,
				signal: null,
			});
		}
	});

	it("ignores malformed lines if a later agent_end succeeds", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);

		const resultPromise = runner.run(baseOptions);
		child.writeRawStdoutLine("not json");
		child.writeStdoutLine(
			agentEnd([
				{ role: "assistant", content: [{ type: "text", text: "recovered" }] },
			]),
		);
		child.emitClose(0);

		expect(await resultPromise).toEqual({
			ok: true,
			assistantText: "recovered",
			toolCallCount: 0,
			durationMs: expect.any(Number),
			meta: { stderr: undefined },
		});
	});

	it("returns no_assistant for agent_end without assistant messages", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);

		const resultPromise = runner.run(baseOptions);
		child.writeStdoutLine(agentEnd([{ role: "user", content: [] }]));
		child.emitClose(0);

		expect(await resultPromise).toEqual({
			ok: false,
			reason: "no_assistant",
			error: "pi agent_end did not include an assistant message",
			durationMs: expect.any(Number),
			meta: { stderr: undefined, sawProtocolOutput: true },
		});
	});

	it("returns no_assistant for empty assistant text", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);

		const resultPromise = runner.run(baseOptions);
		child.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "   " }],
					stopReason: "stop",
				},
			]),
		);
		child.emitClose(0);

		expect(await resultPromise).toEqual({
			ok: false,
			reason: "no_assistant",
			error: "pi assistant produced empty text",
			durationMs: expect.any(Number),
			meta: { stderr: undefined, sawProtocolOutput: true },
		});
	});

	it("surfaces the provider error behind empty assistant text", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);

		const resultPromise = runner.run(baseOptions);
		child.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [],
					stopReason: "error",
					errorMessage:
						"OpenAI API error (400): Unsupported parameter: temperature",
				},
			]),
		);
		child.emitClose(0);

		expect(await resultPromise).toEqual({
			ok: false,
			reason: "no_assistant",
			error:
				"pi assistant produced empty text (provider error: OpenAI API error (400): Unsupported parameter: temperature)",
			durationMs: expect.any(Number),
			meta: { stderr: undefined, sawProtocolOutput: true },
		});
	});

	it("returns no_assistant for empty stdout and successful exit", async () => {
		// Issue #238: an empty-stdout exit-0 primary now fires the one-shot
		// isolated retry. When the isolated attempt ALSO exits 0 with no output,
		// the run settles as no_assistant (the retry must not loop forever) and
		// carries the no-protocol-output marker.
		const first = createMockChild();
		const second = createMockChild();
		const { runner, spawnImpl } = runnerWith([first, second]);

		const resultPromise = runner.run(baseOptions);
		first.emitClose(0);
		await nextTick();
		second.emitClose(0);

		const result = await resultPromise;

		expect(result.ok).toBe(false);
		if (!result.ok) {
			expect(result.reason).toBe("no_assistant");
			expect(result.error).toContain("without emitting agent_end");
			expect(result.meta).toEqual({
				stderr: undefined,
				exitCode: 0,
				signal: null,
				sawProtocolOutput: false,
			});
		}
		expect(spawnImpl).toHaveBeenCalledTimes(2);
		expect(spawnImpl.mock.calls[0]?.[1]).not.toContain("--no-extensions");
		expect(spawnImpl.mock.calls[1]?.[1]).toContain("--no-extensions");
	});

	it("surfaces the error behind a bundled source line on non-zero exit", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);
		const sourceLine =
			// The literal `${VERSION2}` imitates minified source text quoted by a
			// stack trace; it is data, not an interpolation.
			// biome-ignore lint/suspicious/noTemplateCurlyInString: fixture reproduces raw source text
			`263 | ${"FROM cacheInterceptorV${VERSION2} ".repeat(100)}`.slice(
				0,
				3_000,
			);
		const stderr = [
			sourceLine,
			"^",
			"SqliteError: database is locked",
			"    at openDatabase (bundle.js:100:20)",
			"    at runHistorian (runner.js:12:4)",
		].join("\n");

		const resultPromise = runner.run(baseOptions);
		child.writeStderr(stderr);
		child.emitClose(1);

		const result = await resultPromise;

		expect(result.ok).toBe(false);
		if (!result.ok) {
			expect(result.reason).toBe("non_zero_exit");
			expect(result.error).toContain("SqliteError: database is locked");
			expect(result.error).not.toContain(sourceLine);
			expect(result.error).toContain("at openDatabase (bundle.js:100:20)");
		}
	});

	it("keeps the tail when a chatty child exceeds the stderr buffer cap", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);
		const stderr = `${"head-only\n".repeat(2_000)}${"tail-only\n".repeat(2_000)}`;

		const resultPromise = runner.run(baseOptions);
		child.writeStderr(stderr);
		child.emitClose(7);

		const result = await resultPromise;

		expect(result.ok).toBe(false);
		if (!result.ok) {
			expect(result.reason).toBe("non_zero_exit");
			expect(result.error).toContain("tail-only");
			expect(result.error).not.toContain("head-only");
			expect(result.meta?.stderr).toContain("tail-only");
			expect(result.meta?.stderr).not.toContain("head-only");
		}
	});

	it("returns non_zero_exit with stderr and exit metadata", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);

		const resultPromise = runner.run(baseOptions);
		child.writeStderr("auth missing");
		child.emitClose(7);

		const result = await resultPromise;

		expect(result.ok).toBe(false);
		if (!result.ok) {
			expect(result.reason).toBe("non_zero_exit");
			expect(result.error).toContain("code=7");
			expect(result.error).toContain("auth missing");
			expect(result.meta).toEqual({
				stderr: "auth missing",
				exitCode: 7,
				signal: null,
			});
		}
	});

	it("retries a translated provider with the canonical form after a missing-key exit", async () => {
		const first = createMockChild();
		const second = createMockChild();
		const { runner, spawnImpl } = runnerWith([first, second]);

		const resultPromise = runner.run({
			...baseOptions,
			model: "openai/gpt-5.5",
		});
		first.writeStderr(
			"No API key found for openai-codex. Use /login to authenticate.",
		);
		first.emitClose(1);
		await nextTick();
		second.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "direct API success" }],
					stopReason: "stop",
				},
			]),
		);
		second.emitClose(0);

		expect(await resultPromise).toEqual({
			ok: true,
			assistantText: "direct API success",
			toolCallCount: 0,
			durationMs: expect.any(Number),
			meta: { stderr: undefined },
		});
		expect(spawnImpl).toHaveBeenCalledTimes(2);
		expect(spawnImpl.mock.calls[0]?.[1]).toEqual(
			expect.arrayContaining(["--model", "openai-codex/gpt-5.5"]),
		);
		expect(spawnImpl.mock.calls[1]?.[1]).toEqual(
			expect.arrayContaining(["--model", "openai/gpt-5.5"]),
		);
	});

	it("caches the provider form that succeeds for later spawns", async () => {
		const first = createMockChild();
		const second = createMockChild();
		const third = createMockChild();
		const { runner, spawnImpl } = runnerWith([first, second, third]);

		const firstRun = runner.run({ ...baseOptions, model: "openai/gpt-5.5" });
		first.writeStderr(
			"No API key found for openai-codex. Use /login to authenticate.",
		);
		first.emitClose(1);
		await nextTick();
		second.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "first direct success" }],
					stopReason: "stop",
				},
			]),
		);
		second.emitClose(0);
		await firstRun;

		const secondRun = runner.run({ ...baseOptions, model: "openai/gpt-5.4" });
		third.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "cached direct success" }],
					stopReason: "stop",
				},
			]),
		);
		third.emitClose(0);
		await secondRun;

		expect(spawnImpl).toHaveBeenCalledTimes(3);
		expect(spawnImpl.mock.calls[2]?.[1]).toEqual(
			expect.arrayContaining(["--model", "openai/gpt-5.4"]),
		);
	});

	it("does not provider-retry an unrelated stderr failure", async () => {
		const first = createMockChild();
		const { runner, spawnImpl } = runnerWith(first);

		const resultPromise = runner.run({
			...baseOptions,
			model: "openai/gpt-5.5",
		});
		first.writeStderr(
			"No API key found for another-provider. Check configuration.",
		);
		first.emitClose(1);

		const result = await resultPromise;
		expect(result.ok).toBe(false);
		expect(spawnImpl).toHaveBeenCalledTimes(1);
	});

	it("retries google's translated provider with canonical google", async () => {
		const first = createMockChild();
		const second = createMockChild();
		const { runner, spawnImpl } = runnerWith([first, second]);

		const resultPromise = runner.run({
			...baseOptions,
			model: "google/gemini-2.5-pro",
		});
		first.writeStderr(
			"No API key found for google-antigravity. Use /login to authenticate.",
		);
		first.emitClose(1);
		await nextTick();
		second.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "google API success" }],
					stopReason: "stop",
				},
			]),
		);
		second.emitClose(0);
		await resultPromise;

		expect(spawnImpl).toHaveBeenCalledTimes(2);
		expect(spawnImpl.mock.calls[0]?.[1]).toEqual(
			expect.arrayContaining(["--model", "google-antigravity/gemini-2.5-pro"]),
		);
		expect(spawnImpl.mock.calls[1]?.[1]).toEqual(
			expect.arrayContaining(["--model", "google/gemini-2.5-pro"]),
		);
	});

	it("bounds provider and extension retries to three spawns", async () => {
		const first = createMockChild();
		const second = createMockChild();
		const third = createMockChild();
		const { runner, spawnImpl } = runnerWith([first, second, third]);
		const logSpy = spyOn(loggerModule, "sessionLog").mockImplementation(
			() => {},
		);

		try {
			const resultPromise = runner.run({
				...baseOptions,
				model: "openai/gpt-5.5",
			});
			first.writeStderr(
				"No API key found for openai-codex. Use /login to authenticate.",
			);
			first.emitClose(1);
			await nextTick();
			second.writeStderr(COLLISION_STDERR);
			second.emitClose(1);
			await nextTick();
			third.writeStdoutLine(
				agentEnd([
					{
						role: "assistant",
						content: [{ type: "text", text: "bounded success" }],
						stopReason: "stop",
					},
				]),
			);
			third.emitClose(0);

			expect(await resultPromise).toEqual({
				ok: true,
				assistantText: "bounded success",
				toolCallCount: 0,
				durationMs: expect.any(Number),
				meta: { stderr: undefined },
			});
			expect(spawnImpl).toHaveBeenCalledTimes(3);
			expect(spawnImpl.mock.calls[0]?.[1]).toEqual(
				expect.arrayContaining(["--model", "openai-codex/gpt-5.5"]),
			);
			expect(spawnImpl.mock.calls[1]?.[1]).toEqual(
				expect.arrayContaining(["--model", "openai/gpt-5.5"]),
			);
			expect(spawnImpl.mock.calls[1]?.[1]).not.toContain("--no-extensions");
			expect(spawnImpl.mock.calls[2]?.[1]).toEqual(
				expect.arrayContaining(["--model", "openai/gpt-5.5"]),
			);
			expect(spawnImpl.mock.calls[2]?.[1]).toContain("--no-extensions");
		} finally {
			logSpy.mockRestore();
		}
	});

	it("retries once with --no-extensions after an extension turn collision", async () => {
		const first = createMockChild();
		const second = createMockChild();
		const { runner, spawnImpl } = runnerWith([first, second]);
		const logSpy = spyOn(loggerModule, "sessionLog").mockImplementation(
			() => {},
		);

		try {
			const resultPromise = runner.run({
				...baseOptions,
				model: "anthropic/claude-sonnet",
			});
			first.writeStderr(COLLISION_STDERR);
			first.emitClose(1);
			await nextTick();
			second.writeStdoutLine(
				agentEnd([
					{
						role: "assistant",
						content: [{ type: "text", text: "isolated success" }],
						stopReason: "stop",
					},
				]),
			);
			second.emitClose(0);

			expect(await resultPromise).toEqual({
				ok: true,
				assistantText: "isolated success",
				toolCallCount: 0,
				durationMs: expect.any(Number),
				meta: { stderr: undefined },
			});
			expect(spawnImpl).toHaveBeenCalledTimes(2);
			expect(spawnImpl.mock.calls[0]?.[1]).not.toContain("--no-extensions");
			expect(spawnImpl.mock.calls[1]?.[1]).toContain("--no-extensions");
			expect(
				logSpy.mock.calls.some(
					(call) =>
						call[0] === "pi-subagent" && call[1] === ISOLATED_RETRY_LOG_MESSAGE,
				),
			).toBe(true);
		} finally {
			logSpy.mockRestore();
		}
	});

	it("does not retry forever when the isolated retry hits the same collision", async () => {
		const first = createMockChild();
		const second = createMockChild();
		const { runner, spawnImpl } = runnerWith([first, second]);

		const resultPromise = runner.run({
			...baseOptions,
			model: "anthropic/claude-sonnet",
		});
		first.writeStderr(COLLISION_STDERR);
		first.emitClose(1);
		await nextTick();
		second.writeStderr(COLLISION_STDERR);
		second.emitClose(1);

		const result = await resultPromise;
		expect(result.ok).toBe(false);
		if (!result.ok) {
			expect(result.reason).toBe("non_zero_exit");
			expect(result.meta).toEqual({
				stderr: COLLISION_STDERR,
				exitCode: 1,
				signal: null,
			});
		}
		expect(spawnImpl).toHaveBeenCalledTimes(2);
		expect(spawnImpl.mock.calls[1]?.[1]).toContain("--no-extensions");
	});

	it("does not insert an isolated retry for unrelated failures", async () => {
		const first = createMockChild();
		const second = createMockChild();
		const { runner, spawnImpl } = runnerWith([first, second]);

		const resultPromise = runner.run({
			...baseOptions,
			model: "anthropic/primary",
			fallbackModels: ["openai/fallback"],
		});
		first.writeStderr("auth missing");
		first.emitClose(1);
		await nextTick();
		second.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "fallback success" }],
					stopReason: "stop",
				},
			]),
		);
		second.emitClose(0);

		expect(await resultPromise).toEqual({
			ok: true,
			assistantText: "fallback success",
			toolCallCount: 0,
			durationMs: expect.any(Number),
			meta: { stderr: undefined },
		});
		expect(spawnImpl).toHaveBeenCalledTimes(2);
		expect(spawnImpl.mock.calls[0]?.[1]).not.toContain("--no-extensions");
		expect(spawnImpl.mock.calls[1]?.[1]).not.toContain("--no-extensions");
		expect(spawnImpl.mock.calls[1]?.[1]).toEqual(
			expect.arrayContaining(["--model", "openai-codex/fallback"]),
		);
	});

	it("does not start a retry loop when the allowlist already disables discovery", async () => {
		const first = createMockChild();
		const { runner, spawnImpl } = runnerWith(first, {
			subagentExtensions: ["provider-package", "./provider.ts"],
		});
		const logSpy = spyOn(loggerModule, "sessionLog").mockImplementation(
			() => {},
		);

		try {
			const resultPromise = runner.run({
				...baseOptions,
				model: "anthropic/primary",
			});
			first.writeStderr(COLLISION_STDERR);
			first.emitClose(1);

			const result = await resultPromise;
			expect(result.ok).toBe(false);
			expect(spawnImpl).toHaveBeenCalledTimes(1);
			const args = spawnImpl.mock.calls[0]?.[1] as string[];
			expect(args.filter((arg) => arg === "--no-extensions")).toHaveLength(1);
			const firstExtension = args.indexOf("--extension");
			expect(args.slice(firstExtension, firstExtension + 4)).toEqual([
				"--extension",
				join(homedir(), ".pi/agent/provider-package"),
				"--extension",
				join(homedir(), ".pi/agent/provider.ts"),
			]);
			expect(
				logSpy.mock.calls.some(
					(call) => call[1] === ISOLATED_RETRY_LOG_MESSAGE,
				),
			).toBe(false);
		} finally {
			logSpy.mockRestore();
		}
	});

	it("does not start a retry loop when the spawn already disables extensions", async () => {
		const first = createMockChild();
		const second = createMockChild();
		const { runner, spawnImpl } = runnerWith([first, second], {
			extraArgs: ["--no-extensions"],
		});
		const logSpy = spyOn(loggerModule, "sessionLog").mockImplementation(
			() => {},
		);

		try {
			const resultPromise = runner.run({
				...baseOptions,
				model: "anthropic/primary",
				fallbackModels: ["openai/fallback"],
			});
			first.writeStderr(COLLISION_STDERR);
			first.emitClose(1);
			await nextTick();
			second.writeStdoutLine(
				agentEnd([
					{
						role: "assistant",
						content: [{ type: "text", text: "fallback without retry loop" }],
						stopReason: "stop",
					},
				]),
			);
			second.emitClose(0);

			expect(await resultPromise).toEqual({
				ok: true,
				assistantText: "fallback without retry loop",
				toolCallCount: 0,
				durationMs: expect.any(Number),
				meta: { stderr: undefined },
			});
			expect(spawnImpl).toHaveBeenCalledTimes(2);
			expect(spawnImpl.mock.calls[0]?.[1]).toContain("--no-extensions");
			expect(spawnImpl.mock.calls[1]?.[1]).toContain("--no-extensions");
			expect(
				logSpy.mock.calls.some(
					(call) => call[1] === ISOLATED_RETRY_LOG_MESSAGE,
				),
			).toBe(false);
		} finally {
			logSpy.mockRestore();
		}
	});

	it("logs model-unavailable guidance when the isolated retry loses an extension-only model", async () => {
		const first = createMockChild();
		const second = createMockChild();
		const { runner } = runnerWith([first, second]);
		const logSpy = spyOn(loggerModule, "sessionLog").mockImplementation(
			() => {},
		);

		try {
			const resultPromise = runner.run({
				...baseOptions,
				model: "openai/extension-model",
			});
			first.writeStderr(COLLISION_STDERR);
			first.emitClose(1);
			await nextTick();
			second.writeStderr("Unknown model openai-codex/extension-model");
			second.emitClose(1);

			const result = await resultPromise;
			expect(result.ok).toBe(false);
			if (!result.ok) {
				expect(result.reason).toBe("non_zero_exit");
				expect(result.error).toContain(
					ISOLATED_RETRY_MODEL_UNAVAILABLE_LOG_MESSAGE,
				);
				expect(result.error).toContain("Original failure:");
			}
			expect(
				logSpy.mock.calls.some(
					(call) => call[1] === ISOLATED_RETRY_LOG_MESSAGE,
				),
			).toBe(true);
			expect(
				logSpy.mock.calls.some(
					(call) => call[1] === ISOLATED_RETRY_MODEL_UNAVAILABLE_LOG_MESSAGE,
				),
			).toBe(true);
		} finally {
			logSpy.mockRestore();
		}
	});

	it("does not keep isolated mode for the next run", async () => {
		const first = createMockChild();
		const second = createMockChild();
		const third = createMockChild();
		const { runner, spawnImpl } = runnerWith([first, second, third]);

		const degradedRun = runner.run({
			...baseOptions,
			model: "anthropic/claude-sonnet",
		});
		first.writeStderr(COLLISION_STDERR);
		first.emitClose(1);
		await nextTick();
		second.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "isolated success" }],
					stopReason: "stop",
				},
			]),
		);
		second.emitClose(0);
		await degradedRun;

		const freshRun = runner.run({
			...baseOptions,
			model: "anthropic/claude-sonnet",
		});
		third.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "extensions restored" }],
					stopReason: "stop",
				},
			]),
		);
		third.emitClose(0);

		expect(await freshRun).toEqual({
			ok: true,
			assistantText: "extensions restored",
			toolCallCount: 0,
			durationMs: expect.any(Number),
			meta: { stderr: undefined },
		});
		expect(spawnImpl.mock.calls[0]?.[1]).not.toContain("--no-extensions");
		expect(spawnImpl.mock.calls[1]?.[1]).toContain("--no-extensions");
		expect(spawnImpl.mock.calls[2]?.[1]).not.toContain("--no-extensions");
	});

	it("retries once with --no-extensions after a silent exit-0 primary (no agent_end, zero stdout)", async () => {
		// Issue #238: certain user extension sets make Pi --print exit 0 with
		// ZERO stdout (no agent_end). The primary is classified no_assistant
		// with no protocol output, which must fire the one-shot isolated retry
		// instead of falling through every fallback model identically.
		const first = createMockChild();
		const second = createMockChild();
		const { runner, spawnImpl } = runnerWith([first, second]);
		const logSpy = spyOn(loggerModule, "sessionLog").mockImplementation(
			() => {},
		);

		try {
			const resultPromise = runner.run({
				...baseOptions,
				model: "anthropic/claude-sonnet",
			});
			// Primary: exit 0, no stdout written at all.
			first.emitClose(0);
			await nextTick();
			second.writeStdoutLine(
				agentEnd([
					{
						role: "assistant",
						content: [{ type: "text", text: "isolated success" }],
						stopReason: "stop",
					},
				]),
			);
			second.emitClose(0);

			expect(await resultPromise).toEqual({
				ok: true,
				assistantText: "isolated success",
				toolCallCount: 0,
				durationMs: expect.any(Number),
				meta: { stderr: undefined },
			});
			expect(spawnImpl).toHaveBeenCalledTimes(2);
			expect(spawnImpl.mock.calls[0]?.[1]).not.toContain("--no-extensions");
			expect(spawnImpl.mock.calls[1]?.[1]).toContain("--no-extensions");
			expect(
				logSpy.mock.calls.some(
					(call) =>
						call[0] === "pi-subagent" &&
						call[1] === ISOLATED_RETRY_SILENT_LOG_MESSAGE,
				),
			).toBe(true);
		} finally {
			logSpy.mockRestore();
		}
	});

	it("does not fire the isolated retry when agent_end arrived with empty assistant text", async () => {
		// A legitimate empty model response: Pi's machinery worked (agent_end
		// observed) but the model returned only whitespace. This is no_assistant
		// WITH protocol output, so it must fall through to fallback models rather
		// than spend the one-shot isolated retry.
		const child = createMockChild();
		const { runner, spawnImpl } = runnerWith(child);
		const logSpy = spyOn(loggerModule, "sessionLog").mockImplementation(
			() => {},
		);

		try {
			const resultPromise = runner.run({
				...baseOptions,
				model: "anthropic/claude-sonnet",
			});
			child.writeStdoutLine(
				agentEnd([
					{
						role: "assistant",
						content: [{ type: "text", text: "   " }],
						stopReason: "stop",
					},
				]),
			);
			child.emitClose(0);

			const result = await resultPromise;
			expect(result.ok).toBe(false);
			if (!result.ok) {
				expect(result.reason).toBe("no_assistant");
				expect(result.meta).toEqual({
					stderr: undefined,
					sawProtocolOutput: true,
				});
			}
			// No isolated retry: exactly one spawn, discovery left enabled.
			expect(spawnImpl).toHaveBeenCalledTimes(1);
			expect(spawnImpl.mock.calls[0]?.[1]).not.toContain("--no-extensions");
			expect(
				logSpy.mock.calls.some(
					(call) => call[1] === ISOLATED_RETRY_SILENT_LOG_MESSAGE,
				),
			).toBe(false);
		} finally {
			logSpy.mockRestore();
		}
	});

	it("isolated retry argv keeps explicit --extension entries while dropping discovered extensions", () => {
		// The one-shot isolated retry re-runs buildArgs with
		// disableDiscoveredExtensions: true. That must add --no-extensions (drop
		// DISCOVERED user extensions) WITHOUT removing explicit --extension
		// entries — the subagent-entry extension and any user-tier allowlist
		// entries — because those supply the models/tools the child needs.
		const args = buildArgsForTest(
			{
				...baseOptions,
				agent: "dreamer-retrospective",
				model: "anthropic/claude-sonnet",
			},
			{
				disableDiscoveredExtensions: true,
				subagentEntryPath: "/tmp/subagent-entry.js",
				subagentExtensions: ["provider-package"],
			},
		);

		expect(args).toContain("--no-extensions");
		expect(args).toEqual(
			expect.arrayContaining(["--extension", "/tmp/subagent-entry.js"]),
		);
		expect(args).toEqual(
			expect.arrayContaining([
				"--extension",
				join(homedir(), ".pi/agent/provider-package"),
			]),
		);
	});

	it("returns parse_failed when stdout is missing", async () => {
		const child = createMockChild({ stdout: false });
		const { runner } = runnerWith(child);

		expect(await runner.run(baseOptions)).toEqual({
			ok: false,
			reason: "parse_failed",
			error: "pi child process did not expose stdout (stdio misconfigured)",
			durationMs: expect.any(Number),
		});
	});

	it("passes fallback models, cwd, prompt arguments, and merged subagent env through spawn", async () => {
		const child = createMockChild();
		const { runner, spawnImpl } = runnerWith(child);

		const resultPromise = runner.run({
			...baseOptions,
			// Historian now has an explicit read-only --tools allow-list; this asserts
			// that spawn plumbing still passes model/cwd/prompt/env through around it.
			agent: "historian",
			model: "anthropic/primary",
			fallbackModels: ["openai/fallback"],
			cwd: "/workspace/project",
		});
		await awaitChildSignal(child.reading, resultPromise);
		child.writeStdoutLine(
			agentEnd([
				{ role: "assistant", content: [{ type: "text", text: "done" }] },
			]),
		);
		child.emitClose(0);
		await resultPromise;

		expect(spawnImpl).toHaveBeenCalledWith(
			"pi-test",
			expect.any(Array),
			expect.objectContaining({
				cwd: "/workspace/project",
				env: expect.objectContaining({
					...process.env,
					MAGIC_CONTEXT_PI_SUBAGENT: "1",
				}),
			}),
		);
		const spawnArgs = spawnImpl.mock.calls[0]?.[1] as string[] | undefined;
		expect(spawnArgs).toEqual([
			"--print",
			"--mode",
			"json",
			"--no-session",
			"--no-skills",
			"--no-prompt-templates",
			"--no-context-files",
			"--no-tools",
			"--system-prompt",
			expect.stringMatching(/system-prompt\.txt$/),
			"--model",
			"anthropic/primary",
			// No --thinking: thinkingLevel not set in options above.
		]);
		const spawnOptions = spawnImpl.mock.calls[0]?.[2] as
			| { env?: NodeJS.ProcessEnv }
			| undefined;
		expect(spawnOptions?.env).not.toBe(process.env);
	});

	it("keeps the Magic Context env guard when the extension allowlist is active", async () => {
		const child = createMockChild();
		const { runner, spawnImpl } = runnerWith(child, {
			subagentExtensions: ["provider-package"],
		});

		const resultPromise = runner.run({
			...baseOptions,
			model: "anthropic/model",
		});
		child.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "allowlisted" }],
					stopReason: "stop",
				},
			]),
		);
		child.emitClose(0);
		await resultPromise;

		const spawnOptions = spawnImpl.mock.calls[0]?.[2] as
			| { env?: NodeJS.ProcessEnv }
			| undefined;
		expect(spawnOptions?.env).toEqual(
			expect.objectContaining({ MAGIC_CONTEXT_PI_SUBAGENT: "1" }),
		);
	});

	it("does not let a post-terminal child signal override captured success", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);

		const resultPromise = runner.run(baseOptions);
		child.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "looks done" }],
					stopReason: "stop",
				},
			]),
		);
		child.writeStderr("process reported late noise");
		child.emitClose(null, "SIGTERM");

		expect(await resultPromise).toEqual({
			ok: true,
			assistantText: "looks done",
			toolCallCount: 0,
			durationMs: expect.any(Number),
			meta: { stderr: "process reported late noise" },
		});
	});

	it("retries fallback models by spawning fresh children", async () => {
		const first = createMockChild();
		const second = createMockChild();
		let spawnCount = 0;
		const spawnImpl = mock(() => {
			spawnCount += 1;
			return (spawnCount === 1 ? first : second) as never;
		});
		const runner = new PiSubagentRunner({
			piBinary: "pi-test",
			spawnImpl: spawnImpl as never,
		});

		const resultPromise = runner.run({
			...baseOptions,
			model: "anthropic/primary",
			fallbackModels: ["openai/fallback"],
		});
		first.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "bad" }],
					stopReason: "error",
				},
			]),
		);
		first.emitClose(0);
		await awaitChildSignal(second.reading, resultPromise);
		second.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "good" }],
					stopReason: "stop",
				},
			]),
		);
		second.emitClose(0);

		expect(await resultPromise).toEqual({
			ok: true,
			assistantText: "good",
			toolCallCount: 0,
			durationMs: expect.any(Number),
			meta: { stderr: undefined },
		});
		expect(spawnImpl).toHaveBeenCalledTimes(2);
		expect(spawnImpl.mock.calls[0]?.[1]).toEqual(
			expect.arrayContaining(["--model", "anthropic/primary"]),
		);
		// The canonical (OpenCode) `openai/` provider is translated to Pi's
		// `openai-codex/` form at the spawn boundary.
		expect(spawnImpl.mock.calls[1]?.[1]).toEqual(
			expect.arrayContaining(["--model", "openai-codex/fallback"]),
		);
	});

	it("plain Pi never reads a loading-phase host tool registry", async () => {
		const getTools = mock(() => {
			throw new Error(
				"Extension runtime not initialized. Action methods cannot be called during extension loading.",
			);
		});
		configurePiSubagentHostTools(getTools);
		for (const agent of [
			"historian",
			"historian-recomp",
			"dreamer-memory-mapper",
		]) {
			const child = createMockChild();
			const { runner, spawnImpl } = runnerWith(child, {
				invocation: { command: "pi-test", prefixArgs: [], targetHarness: "pi" },
				getHostToolNames: getTools,
			});
			const result = runner.run({ ...baseOptions, agent });
			child.writeStdoutLine(
				agentEnd([
					{ role: "assistant", content: [{ type: "text", text: "done" }] },
				]),
			);
			child.emitClose(0);
			expect((await result).ok).toBe(true);
			expect(spawnImpl).toHaveBeenCalledTimes(1);
			if (agent === "dreamer-memory-mapper") {
				const args = spawnImpl.mock.calls[0]?.[1] as string[];
				expect(args[args.indexOf("--tools") + 1]).toBe(
					"read,grep,find,ls,aft_outline,aft_zoom,aft_search",
				);
			}
		}
		expect(getTools).not.toHaveBeenCalled();
	});

	it("OMP launches with its normal tools when the host registry is not initialized", async () => {
		configurePiSubagentHostTools(() => {
			throw new Error(
				"Extension runtime not initialized. Action methods cannot be called during extension loading.",
			);
		});
		const child = createMockChild();
		const { runner, spawnImpl } = runnerWith(child, {
			invocation: { command: "omp-test", prefixArgs: [], targetHarness: "omp" },
		});
		const result = runner.run({
			...baseOptions,
			agent: "dreamer-memory-mapper",
		});
		child.writeStdoutLine(
			agentEnd([
				{ role: "assistant", content: [{ type: "text", text: "done" }] },
			]),
		);
		child.emitClose(0);
		expect((await result).ok).toBe(true);
		const args = spawnImpl.mock.calls[0]?.[1] as string[];
		expect(args[args.indexOf("--tools") + 1]).toBe("read,grep,glob");
	});

	it("applies the host tool intersection to fallback child invocations", async () => {
		const first = createMockChild();
		const second = createMockChild();
		let spawnCount = 0;
		const spawnImpl = mock(() => {
			spawnCount += 1;
			return (spawnCount === 1 ? first : second) as never;
		});
		const runner = new PiSubagentRunner({
			invocation: {
				command: "omp-test",
				prefixArgs: [],
				targetHarness: "omp",
			},
			getHostToolNames: () => ["read", "glob"],
			spawnImpl: spawnImpl as never,
		});

		const resultPromise = runner.run({
			...baseOptions,
			agent: "dreamer-memory-mapper",
			model: "anthropic/primary",
			fallbackModels: ["openai/fallback"],
		});
		first.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "primary failed" }],
					stopReason: "error",
				},
			]),
		);
		first.emitClose(0);
		await nextTick();
		second.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "fallback succeeded" }],
					stopReason: "stop",
				},
			]),
		);
		second.emitClose(0);

		expect(await resultPromise).toMatchObject({
			ok: true,
			assistantText: "fallback succeeded",
		});
		expect(spawnImpl).toHaveBeenCalledTimes(2);
		for (const [, argv] of spawnImpl.mock.calls) {
			const args = argv as string[];
			const toolsIndex = args.indexOf("--tools");
			expect(toolsIndex).toBeGreaterThanOrEqual(0);
			expect(args[toolsIndex + 1]).toBe("read,glob");
			expect(args[toolsIndex + 1]).not.toContain("grep");
		}
	});

	it("retries fallback models after empty assistant text", async () => {
		const first = createMockChild();
		const second = createMockChild();
		let spawnCount = 0;
		const spawnImpl = mock(() => {
			spawnCount += 1;
			return (spawnCount === 1 ? first : second) as never;
		});
		const runner = new PiSubagentRunner({
			piBinary: "pi-test",
			spawnImpl: spawnImpl as never,
		});

		const resultPromise = runner.run({
			...baseOptions,
			model: "anthropic/primary",
			fallbackModels: ["openai/fallback"],
		});
		first.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: " " }],
					stopReason: "stop",
				},
			]),
		);
		first.emitClose(0);
		await awaitChildSignal(second.reading, resultPromise);
		second.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "fallback text" }],
					stopReason: "stop",
				},
			]),
		);
		second.emitClose(0);

		expect(await resultPromise).toEqual({
			ok: true,
			assistantText: "fallback text",
			toolCallCount: 0,
			durationMs: expect.any(Number),
			meta: { stderr: undefined },
		});
		expect(spawnImpl).toHaveBeenCalledTimes(2);
	});

	it("returns timeout and terminates a child that never closes", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);

		jest.useFakeTimers({ doNotFake: ["setImmediate"] });
		try {
			const run = runner.run({ ...baseOptions, timeoutMs: 20 });
			await awaitChildSignal(child.reading, run);
			jest.advanceTimersByTime(19);
			expect(child.killSignals).toEqual([]);
			jest.advanceTimersByTime(1);
			const result = await run;
			expect(result).toMatchObject({
				ok: false,
				reason: "timeout",
				error: expect.stringContaining("20ms"),
			});
			expect(child.killSignals).toEqual(["SIGTERM"]);
		} finally {
			jest.useRealTimers();
		}
	});

	it("returns abort without spawning when caller signal is already aborted", async () => {
		const child = createMockChild();
		const { runner, spawnImpl } = runnerWith(child);
		const controller = new AbortController();
		controller.abort();

		const result = await runner.run({
			...baseOptions,
			signal: controller.signal,
		});

		expect(spawnImpl).not.toHaveBeenCalled();
		expect(result.ok).toBe(false);
		if (!result.ok) {
			expect(result.reason).toBe("abort");
		}
		expect(child.kill).not.toHaveBeenCalled();
	});

	it("returns abort and terminates the child when the caller signal aborts", async () => {
		const child = createMockChild();
		const { runner, spawnImpl } = runnerWith(child);
		const controller = new AbortController();

		const resultPromise = runner.run({
			...baseOptions,
			signal: controller.signal,
		});
		controller.abort();

		const result = await resultPromise;

		expect(spawnImpl).toHaveBeenCalledTimes(1);
		expect(result.ok).toBe(false);
		if (!result.ok) {
			expect(result.reason).toBe("abort");
			expect(result.error).toContain("aborted by caller");
		}
		expect(child.kill).toHaveBeenCalledWith("SIGTERM");
		expect(child.killSignals).toEqual(["SIGTERM"]);
	});

	it("preserves mapping decisions from intermediate turns on abort", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);
		const controller = new AbortController();
		const resultPromise = runner.run({
			...baseOptions,
			agent: "dreamer-memory-mapper",
			signal: controller.signal,
		});
		const message = {
			role: "assistant",
			stopReason: "toolUse",
			content: [
				{
					type: "text",
					text: '<mappings><memory id="1" files="src/fact.ts"/>',
				},
				{
					type: "toolCall",
					id: "read-1",
					name: "read",
					arguments: { path: "src/next.ts" },
				},
			],
		};
		child.writeStdoutLine({ type: "message_end", message });
		controller.abort();
		const result = await resultPromise;
		expect(result.ok).toBe(false);
		expect(result.meta?.mappingMessages).toEqual([message]);
	});

	it("preserves the mapping emitted on the token-stop turn", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);
		const resultPromise = runner.run({
			...baseOptions,
			agent: "dreamer-memory-mapper",
			tokenBudget: 10,
		});
		const message = {
			role: "assistant",
			stopReason: "toolUse",
			usage: { input: 100 },
			content: [
				{ type: "text", text: '<mappings><memory id="1" independent="true"/>' },
			],
		};
		child.writeStdoutLine({ type: "message_end", message });
		const result = await resultPromise;
		expect(!result.ok && result.reason).toBe("token_budget");
		expect(result.meta?.mappingMessages).toEqual([message]);
	});

	it("does not send SIGKILL when child exits after SIGTERM before escalation timeout", () => {
		jest.useFakeTimers({ doNotFake: ["setImmediate"] });
		const child = createMockChild();

		__test.terminateChild(child as never);
		jest.advanceTimersByTime(1_999);
		expect(child.killSignals).toEqual(["SIGTERM"]);
		child.emitExit(0, null);
		jest.advanceTimersByTime(1);

		expect(child.killSignals).toEqual(["SIGTERM"]);
	});

	it("sends SIGKILL when child remains alive past escalation timeout", () => {
		jest.useFakeTimers({ doNotFake: ["setImmediate"] });
		const child = createMockChild();

		__test.terminateChild(child as never);
		jest.advanceTimersByTime(1_999);
		expect(child.killSignals).toEqual(["SIGTERM"]);
		jest.advanceTimersByTime(1);

		expect(child.killSignals).toEqual(["SIGTERM", "SIGKILL"]);
	});
});

describe("Pi subagent schema-fence probe", () => {
	it("does not spawn a Pi child when the shared database is newer than this build", async () => {
		const dataHome = createTestTempDirFromPath(
			join(tmpdir(), "mc-pi-fence-probe-"),
		);
		try {
			process.env.MAGIC_CONTEXT_TEST_DATA_DIR = dataHome;
			process.env.XDG_DATA_HOME = dataHome;
			closeDatabase();
			__resetSchemaFenceStateForTests();
			const db = openDatabase();
			if (!db) throw new Error("expected a fresh test database");
			db.prepare(
				"INSERT INTO schema_migrations(version, description, applied_at) VALUES (?, ?, ?)",
			).run(LATEST_SUPPORTED_VERSION + 1, "future schema", Date.now());

			const { runner, spawnImpl } = runnerWith(createMockChild());
			const result = await runner.run(baseOptions);

			// Removing the pre-spawn probe makes this fake process launch, so the
			// assertion proves Pi shares the stale-build fence rather than merely
			// returning a matching failure from a later path.
			expect(spawnImpl).not.toHaveBeenCalled();
			expect(result).toMatchObject({
				ok: false,
				reason: "spawn_failed",
				error: expect.stringContaining(
					"plugin build is older than its database",
				),
			});
		} finally {
			closeDatabase();
			__resetSchemaFenceStateForTests();
			if (originalTestDataDir === undefined)
				delete process.env.MAGIC_CONTEXT_TEST_DATA_DIR;
			else process.env.MAGIC_CONTEXT_TEST_DATA_DIR = originalTestDataDir;
			if (originalXdgDataHome === undefined) delete process.env.XDG_DATA_HOME;
			else process.env.XDG_DATA_HOME = originalXdgDataHome;
			rmSync(dataHome, { recursive: true, force: true });
		}
	});
});

describe("child observability", () => {
	it("warns once for replaced prompts and never for identical prompts", async () => {
		const { createHash } = await import("node:crypto");
		const log = spyOn(loggerModule, "sessionLog").mockImplementation(() => {});
		try {
			for (const changed of [false, true]) {
				log.mockClear();
				const child = createMockChild();
				const { runner } = runnerWith(child);
				const run = runner.run(baseOptions);
				await awaitChildSignal(child.reading, run);
				const text = changed ? "another persona" : baseOptions.systemPrompt;
				const event = {
					type: "mc_system_prompt",
					bytes: Buffer.byteLength(text),
					sha256: createHash("sha256").update(text).digest("hex"),
					containsIntended: !changed,
				};
				child.writeStdoutLine(event);
				child.writeStdoutLine(event);
				child.writeStdoutLine({
					type: "message_end",
					message: {
						role: "assistant",
						stopReason: "stop",
						content: [{ type: "text", text: "done" }],
					},
				});
				child.emitClose();
				await run;
				const warnings = log.mock.calls.filter((args) =>
					String(args[1]).startsWith("subagent_system_prompt_replaced "),
				);
				expect(warnings.length).toBe(changed ? 1 : 0);
			}
		} finally {
			log.mockRestore();
		}
	});

	it("logs exact step, tool output byte and prompt token counts without terminal duplication", async () => {
		const log = spyOn(loggerModule, "sessionLog").mockImplementation(() => {});
		try {
			const child = createMockChild();
			const { runner } = runnerWith(child);
			const run = runner.run(baseOptions);
			await awaitChildSignal(child.reading, run);
			const messages = [
				{
					role: "assistant",
					stopReason: "toolUse",
					usage: { input: 10, cacheRead: 20, cacheWrite: 5 },
					content: [
						{ type: "toolCall", id: "a", name: "read" },
						{ type: "toolCall", id: "b", name: "read" },
					],
				},
				{
					role: "assistant",
					stopReason: "stop",
					usage: { input: 7, cacheRead: 40 },
					content: [{ type: "text", text: "done" }],
				},
			];
			child.writeStdoutLine({ type: "message_end", message: messages[0] });
			for (const id of ["a", "b"])
				child.writeStdoutLine({
					type: "tool_execution_end",
					toolCallId: id,
					toolName: "read",
					result: { content: [{ type: "text", text: "é" }] },
				});
			child.writeStdoutLine({
				type: "message_end",
				message: {
					role: "toolResult",
					toolCallId: "a",
					content: [{ type: "text", text: "é" }],
				},
			});
			child.writeStdoutLine({ type: "message_end", message: messages[1] });
			child.writeStdoutLine({ type: "agent_end", messages });
			child.emitClose();
			await run;
			const lines = log.mock.calls.filter((args) =>
				String(args[1]).startsWith("subagent_telemetry "),
			);
			expect(lines).toHaveLength(1);
			const summary = JSON.parse(
				String(lines[0]?.[1]).slice("subagent_telemetry ".length),
			);
			expect(summary.steps).toBe(2);
			expect(summary.tools).toEqual({ read: { calls: 2, outputBytes: 4 } });
			expect(summary.promptTokens).toEqual({ first: 35, last: 47, max: 47 });
		} finally {
			log.mockRestore();
		}
	});

	it("aborts over-cap streams with step_limit", async () => {
		const child = createMockChild();
		const { runner } = runnerWith(child);
		const run = runner.run({ ...baseOptions, agent: "dreamer-classifier" });
		await awaitChildSignal(child.reading, run);
		for (let n = 0; n < 5; n++)
			child.writeStdoutLine({
				type: "message_end",
				message: { role: "assistant", stopReason: "toolUse", content: [] },
			});
		const killed = child.killed;
		child.emitClose();
		const result = await run;
		expect(result.ok).toBe(false);
		expect(!result.ok && result.reason).toBe("step_limit");
		expect(killed).toBe(true);
	});
});

it("accepts provenance redirected to chunked stderr by Pi's output guard", async () => {
	const { promptFingerprint } = await import("./subagent-telemetry");
	const log = spyOn(loggerModule, "sessionLog").mockImplementation(() => {});
	try {
		const child = createMockChild();
		const { runner } = runnerWith(child);
		const run = runner.run(baseOptions);
		await awaitChildSignal(child.reading, run);
		const line = `${JSON.stringify({
			type: "mc_system_prompt",
			...promptFingerprint("replacement"),
			containsIntended: false,
		})}\n`;
		child.writeStderr(line.slice(0, 10));
		child.writeStderr(line.slice(10));
		child.writeStdoutLine({
			type: "message_end",
			message: {
				role: "assistant",
				stopReason: "stop",
				content: [{ type: "text", text: "done" }],
			},
		});
		child.emitClose();
		await run;
		expect(
			log.mock.calls.filter((args) =>
				String(args[1]).startsWith("subagent_system_prompt_replaced "),
			),
		).toHaveLength(1);
	} finally {
		log.mockRestore();
	}
});

describe("Pi dreamer prompt-token budget", () => {
	it("hard-stops at soft limit when the lean tool guard is unavailable", async () => {
		const child = createMockChild();
		const { runner, spawnImpl } = runnerWith(child, {
			invocation: { command: "pi-test", prefixArgs: [], targetHarness: "pi" },
		});
		const run = runner.run({
			...baseOptions,
			agent: "dreamer-memory-mapper",
			tokenBudget: 100,
		});
		await awaitChildSignal(child.reading, run);
		expect(spawnImpl.mock.calls[0]?.[1]).toContain("json");
		child.writeStdoutLine({
			type: "message_end",
			message: {
				role: "assistant",
				usage: { input: 81 },
				stopReason: "toolUse",
				content: [{ type: "toolCall", name: "read" }],
			},
		});
		expect(await run).toMatchObject({
			ok: false,
			reason: "token_budget",
			meta: { tokenBudget: { finalizeFired: false } },
		});
		expect(child.stdinText).not.toContain("dreamer-finalize");
	});
	const invocation = {
		command: "pi-test",
		prefixArgs: [],
		targetHarness: "pi" as const,
	};
	async function started(tokenBudget = 100) {
		const child = createMockChild();
		const { runner, spawnImpl } = runnerWith(child, {
			invocation,
			subagentExtensions: ["subagent-entry.js"],
		});
		const run = runner.run({
			...baseOptions,
			agent: "dreamer-memory-mapper",
			tokenBudget,
		});
		await awaitChildSignal(child.waitForStdinText("dreamer-initial"), run);
		expect(child.stdinText).toContain("dreamer-initial");
		expect(spawnImpl.mock.calls[0]?.[1]).toContain("rpc");
		return { child, run, spawnImpl };
	}

	// A dreamer child runs Pi in RPC mode, where a missing key fails the
	// `prompt` command itself: the runner reports `model_failed` with Pi's
	// message in `error` and nothing on stderr.
	async function promptRefused(error: string, children: number) {
		const kids = Array.from({ length: children }, () => createMockChild());
		const { runner, spawnImpl } = runnerWith(kids, {
			invocation,
			subagentExtensions: ["subagent-entry.js"],
		});
		const run = runner.run({
			...baseOptions,
			model: "openai/gpt-5.5",
			agent: "dreamer-memory-mapper",
			tokenBudget: 100,
		});
		const starter = kids[0];
		if (!starter) throw new Error("missing dreamer child fixture");
		await awaitChildSignal(starter.waitForStdinText("dreamer-initial"), run);
		kids[0]?.writeStdoutLine({
			type: "response",
			command: "prompt",
			success: false,
			error,
		});
		return { kids, run, spawnImpl };
	}

	it("retries the canonical provider when the RPC prompt fails for a missing key", async () => {
		const { kids, run, spawnImpl } = await promptRefused(
			"No API key found for openai-codex.",
			2,
		);
		const fallback = kids[1];
		if (!fallback) throw new Error("missing fallback dreamer child fixture");
		await awaitChildSignal(fallback.reading, run);
		kids[1]?.writeStdoutLine({
			type: "message_end",
			message: {
				role: "assistant",
				usage: { input: 1 },
				stopReason: "stop",
				content: [{ type: "text", text: "direct API success" }],
			},
		});
		kids[1]?.emitClose();
		expect(await run).toMatchObject({ ok: true });
		expect(spawnImpl).toHaveBeenCalledTimes(2);
		expect(spawnImpl.mock.calls[0]?.[1]).toEqual(
			expect.arrayContaining(["--model", "openai-codex/gpt-5.5"]),
		);
		expect(spawnImpl.mock.calls[1]?.[1]).toEqual(
			expect.arrayContaining(["--model", "openai/gpt-5.5"]),
		);
	});

	it("does not retry the canonical provider when the RPC prompt fails otherwise", async () => {
		const { run, spawnImpl } = await promptRefused("model overloaded", 1);
		expect(await run).toMatchObject({
			ok: false,
			reason: "model_failed",
			error: "model overloaded",
		});
		expect(spawnImpl).toHaveBeenCalledTimes(1);
	});

	it("finalizes the mapper before its step cap and retains a partial manifest below token budget", async () => {
		const { child, run } = await started(3_000_000);
		for (let step = 1; step <= 58; step++)
			child.writeStdoutLine({
				type: "message_end",
				message: {
					role: "assistant",
					usage: { input: 1 },
					stopReason: "toolUse",
					content: [{ type: "toolCall", id: `read-${step}`, name: "read" }],
				},
			});
		const steered = child.stdinText.includes("dreamer-finalize");
		child.writeStdoutLine({
			type: "message_end",
			message: {
				role: "assistant",
				usage: { input: 1 },
				stopReason: "stop",
				content: [
					{ type: "text", text: '<verify><verified id="1"/></verify>' },
				],
			},
		});
		child.emitClose();
		expect(await run).toMatchObject({
			ok: true,
			meta: { tokenBudget: { spent: 59, finalizeFired: true } },
		});
		expect(steered).toBe(true);
		expect(child.stdinText.match(/dreamer-finalize/g)).toHaveLength(1);
	});

	it("does not steer a completed under-budget child", async () => {
		const { child, run } = await started();
		child.writeStdoutLine({
			type: "message_end",
			message: {
				role: "assistant",
				usage: { input: 50 },
				stopReason: "stop",
				content: [{ type: "text", text: "<mappings/>" }],
			},
		});
		child.emitClose();
		expect(await run).toMatchObject({ ok: true, assistantText: "<mappings/>" });
		expect(child.stdinText).not.toContain("dreamer-finalize");
	});

	it("steers once at 80%, retains its tools, and accepts a final manifest", async () => {
		const { child, run, spawnImpl } = await started();
		const argsBefore = JSON.stringify(spawnImpl.mock.calls[0]?.[1]);
		child.writeStdoutLine({
			type: "message_end",
			message: {
				role: "assistant",
				usage: { input: 20, cacheRead: 61, cacheWrite: 0 },
				stopReason: "toolUse",
				content: [{ type: "toolCall", name: "read" }],
			},
		});
		await awaitChildSignal(child.waitForStdinText("dreamer-finalize"), run);
		expect(child.stdinText.match(/dreamer-finalize/g)).toHaveLength(1);
		expect(child.stdinText).toContain("no more tool calls");
		expect(JSON.stringify(spawnImpl.mock.calls[0]?.[1])).toBe(argsBefore);
		child.writeStdoutLine({
			type: "message_end",
			message: {
				role: "assistant",
				usage: { input: 1 },
				stopReason: "stop",
				content: [{ type: "text", text: "<mappings/>" }],
			},
		});
		child.emitClose();
		const result = await run;
		expect(result).toMatchObject({ ok: true, assistantText: "<mappings/>" });
	});

	it("hard-stops at 100% even after only one refused call", async () => {
		const { child, run } = await started();
		child.writeStdoutLine({
			type: "message_end",
			message: {
				role: "assistant",
				usage: { input: 81 },
				stopReason: "toolUse",
				content: [{ type: "toolCall", name: "read" }],
			},
		});
		child.writeStdoutLine({
			type: "tool_execution_end",
			toolCallId: "blocked-1",
			toolName: "read",
			isError: true,
			result: {
				content: [
					{
						type: "text",
						text: "Out of token budget: no more tool calls. Output your result now.",
					},
				],
			},
		});
		child.writeStdoutLine({
			type: "message_end",
			message: {
				role: "assistant",
				usage: { input: 19 },
				stopReason: "toolUse",
				content: [{ type: "toolCall", name: "read" }],
			},
		});
		expect(await run).toMatchObject({ ok: false, reason: "token_budget" });
	});

	it("hard-stops after two blocked post-finalize calls", async () => {
		const { child, run } = await started();
		child.writeStdoutLine({
			type: "message_end",
			message: {
				role: "assistant",
				usage: { input: 81 },
				stopReason: "toolUse",
				content: [{ type: "toolCall", id: "pending", name: "read" }],
			},
		});
		for (let i = 0; i < 2; i++)
			child.writeStdoutLine({
				type: "tool_execution_end",
				toolCallId: `blocked-${i}`,
				toolName: "read",
				isError: true,
				result: {
					content: [
						{
							type: "text",
							text: "Out of token budget: no more tool calls. Output your result now.",
						},
					],
				},
			});
		child.emitClose();
		expect(await run).toMatchObject({
			ok: false,
			reason: "token_budget",
			error: "MC-D11: Pi dreamer made two calls after finalize",
			meta: { tokenBudget: { refusedCalls: 2 } },
		});
	});

	async function budgetScript(tokenBudget = 100) {
		const child = createMockChild();
		const { runner } = runnerWith(child, {
			invocation,
			subagentExtensions: ["subagent-entry.js"],
		});
		const prompt = once(child.stdin, "data");
		const run = runner.run({
			...baseOptions,
			agent: "dreamer-memory-mapper",
			tokenBudget,
		});
		await prompt;
		const issueCalls = (input: number, ...ids: string[]) =>
			child.writeStdoutLine({
				type: "message_end",
				message: {
					role: "assistant",
					usage: { input },
					stopReason: "toolUse",
					content: ids.map((id) => ({ type: "toolCall", id, name: "read" })),
				},
			});
		const queueSteer = (disposition?: "handled") => {
			expect(child.stdinText).toContain("dreamer-finalize");
			child.writeStdoutLine({
				type: "response",
				command: "steer",
				id: "dreamer-finalize",
				success: true,
				...(disposition && { data: { disposition } }),
			});
		};
		const sendUserMessage = (text: string) => {
			child.writeStdoutLine({
				type: "message_end",
				message: {
					role: "user",
					content: [{ type: "text", text }],
				},
			});
		};
		const deliverSteer = (suffix = "") => {
			const steer = JSON.parse(child.stdinText.trimEnd().split("\n").at(-1)!);
			sendUserMessage(steer.message + suffix);
		};
		const refuse = (id?: string) =>
			child.writeStdoutLine({
				type: "tool_execution_end",
				toolCallId: id,
				toolName: "read",
				isError: true,
				result: {
					content: [
						{
							type: "text",
							text: "Out of token budget: no more tool calls. Output your result now.",
						},
					],
				},
			});
		const answer = () => {
			child.writeStdoutLine({
				type: "message_end",
				message: {
					role: "assistant",
					usage: { input: 1 },
					stopReason: "stop",
					content: [
						{ type: "text", text: '<verify><verified id="1"/></verify>' },
					],
				},
			});
			child.emitClose();
		};
		return {
			child,
			run,
			issueCalls,
			queueSteer,
			deliverSteer,
			sendUserMessage,
			refuse,
			answer,
		};
	}

	it.each([
		2, 3,
	])("accepts the finalize answer after %i pending reads are refused", async (count) => {
		const { run, issueCalls, queueSteer, deliverSteer, refuse, answer } =
			await budgetScript();
		const ids = Array.from({ length: count }, (_, i) => `queued-${i}`);
		issueCalls(81, ...ids);
		refuse(ids[0]!);
		queueSteer();
		for (const id of ids.slice(1).reverse()) refuse(id);
		deliverSteer();
		answer();
		expect(await run).toMatchObject({
			ok: true,
			assistantText: '<verify><verified id="1"/></verify>',
			meta: { tokenBudget: { finalizeFired: true, refusedCalls: 0 } },
		});
	});

	it("spares a refused pending read but stops after two reads issued in response to finalize", async () => {
		const { child, run, issueCalls, queueSteer, deliverSteer, refuse } =
			await budgetScript();
		issueCalls(81, "pending");
		queueSteer();
		deliverSteer();
		refuse("pending");
		issueCalls(1, "post-1", "post-2");
		refuse("post-1");
		const killedAfterFirstPost = child.killed;
		refuse("post-2");
		child.emitClose();
		expect(await run).toMatchObject({
			ok: false,
			reason: "token_budget",
			error: "MC-D11: Pi dreamer made two calls after finalize",
			meta: { tokenBudget: { finalizeFired: true, refusedCalls: 2 } },
		});
		expect(killedAfterFirstPost).toBe(false);
	});

	it("still stops on the second read after finalize with no pending calls", async () => {
		const { child, run, issueCalls, queueSteer, deliverSteer, refuse } =
			await budgetScript();
		issueCalls(81);
		queueSteer();
		deliverSteer();
		issueCalls(1, "post-1", "post-2");
		refuse("post-1");
		expect(child.killed).toBe(false);
		refuse("post-2");
		child.emitClose();
		expect(await run).toMatchObject({
			ok: false,
			reason: "token_budget",
			error: "MC-D11: Pi dreamer made two calls after finalize",
			meta: { tokenBudget: { finalizeFired: true, refusedCalls: 2 } },
		});
	});

	it("does not count reads from a new reply that began before steer delivery", async () => {
		const { run, issueCalls, queueSteer, deliverSteer, refuse, answer } =
			await budgetScript();
		issueCalls(81, "pending");
		refuse("pending");
		queueSteer();
		issueCalls(1, "late-1", "late-2");
		refuse("late-1");
		refuse("late-2");
		deliverSteer();
		answer();
		expect(await run).toMatchObject({
			ok: true,
			assistantText: '<verify><verified id="1"/></verify>',
			meta: { tokenBudget: { finalizeFired: true, refusedCalls: 0 } },
		});
	});

	it.each([
		"undelivered",
		"rewritten",
	] as const)("bounds the exemption when the steer is %s", async (delivery) => {
		const { child, run, issueCalls, queueSteer, deliverSteer, refuse } =
			await budgetScript();
		issueCalls(81, "pending");
		queueSteer();
		refuse("pending");
		if (delivery === "rewritten") deliverSteer(" (added by an input handler)");
		for (const id of ["slipped", "post-1", "post-2"]) {
			issueCalls(2, id);
			refuse(id);
		}
		child.emitClose();
		expect(await run).toMatchObject({
			ok: false,
			error: "MC-D11: Pi dreamer made two calls after finalize",
			meta: { tokenBudget: { spent: 87, refusedCalls: 2, hardStopped: true } },
		});
	});

	it("bounds the exemption after a step-reserve finalize with no delivery", async () => {
		const { child, run, issueCalls, queueSteer, refuse } =
			await budgetScript(3_000_000);
		for (let i = 1; i <= 57; i++) issueCalls(10, `read-${i}`);
		issueCalls(10, "pending");
		queueSteer();
		refuse("pending");
		issueCalls(10, "slipped");
		refuse("slipped");
		issueCalls(10, "post-1", "post-2");
		refuse("post-1");
		refuse("post-2");
		child.emitClose();
		expect(await run).toMatchObject({
			ok: false,
			error: "MC-D11: Pi dreamer made two calls after finalize",
			meta: {
				tokenBudget: { spent: 600, finalizeFired: true, refusedCalls: 2 },
			},
		});
	});

	it("does not mistake an unrelated user message for the finalize steer", async () => {
		const {
			run,
			issueCalls,
			queueSteer,
			sendUserMessage,
			deliverSteer,
			refuse,
			answer,
		} = await budgetScript();
		issueCalls(81, "pending");
		queueSteer();
		refuse("pending");
		sendUserMessage("An unrelated message");
		issueCalls(1, "slipped-1", "slipped-2");
		refuse("slipped-1");
		refuse("slipped-2");
		deliverSteer();
		answer();
		expect(await run).toMatchObject({
			ok: true,
			meta: { tokenBudget: { refusedCalls: 0 } },
		});
	});

	it("spares three calls in each of the two eligible replies then counts two after delivery", async () => {
		const { child, run, issueCalls, queueSteer, deliverSteer, refuse } =
			await budgetScript();
		issueCalls(81, "pending-1", "pending-2", "pending-3");
		queueSteer();
		for (const id of ["pending-1", "pending-2", "pending-3"]) refuse(id);
		issueCalls(1, "slipped-1", "slipped-2", "slipped-3");
		for (const id of ["slipped-1", "slipped-2", "slipped-3"]) refuse(id);
		deliverSteer();
		for (const id of ["post-1", "post-2"]) {
			issueCalls(1, id);
			refuse(id);
		}
		child.emitClose();
		expect(await run).toMatchObject({
			ok: false,
			error: "MC-D11: Pi dreamer made two calls after finalize",
			meta: { tokenBudget: { spent: 84, refusedCalls: 2 } },
		});
	});

	it("ends a finalized run when the RPC input pipe breaks", async () => {
		const { child, run, issueCalls } = await budgetScript();
		issueCalls(81, "pending");
		child.stdin.emit("error", new Error("write EPIPE"));
		expect(await run).toMatchObject({
			ok: false,
			reason: "token_budget",
			error: "Pi RPC input failed: write EPIPE",
		});
	});

	it.each([
		"result",
		"invocation",
	] as const)("counts refusals without ids on the %s", async (missing) => {
		const { child, run, issueCalls, refuse } = await budgetScript();
		if (missing === "result") {
			issueCalls(81, "pending-a", "pending-b");
			refuse();
			refuse();
		} else {
			child.writeStdoutLine({
				type: "message_end",
				message: {
					role: "assistant",
					stopReason: "toolUse",
					usage: { input: 81 },
					content: [
						{ type: "toolCall", name: "read" },
						{ type: "toolCall", name: "read" },
					],
				},
			});
			refuse("pending-a");
			refuse("pending-b");
		}
		child.emitClose();
		expect(await run).toMatchObject({
			ok: false,
			error: "MC-D11: Pi dreamer made two calls after finalize",
			meta: { tokenBudget: { refusedCalls: 2 } },
		});
	});

	it.each([
		false,
		true,
	])("counts reused tool IDs after delivery (retry: %s)", async (retry) => {
		const { child, run, issueCalls, queueSteer, deliverSteer, refuse } =
			await budgetScript();
		issueCalls(81, "dup");
		queueSteer();
		refuse("dup");
		deliverSteer();
		if (retry) {
			child.writeStdoutLine({
				type: "message_end",
				message: {
					role: "assistant",
					stopReason: "error",
					usage: { input: 0 },
					content: [],
				},
			});
			child.writeStdoutLine({ type: "auto_retry_start" });
		}
		issueCalls(2, "dup", "post");
		refuse("dup");
		refuse("post");
		child.emitClose();
		expect(await run).toMatchObject({
			ok: false,
			error: "MC-D11: Pi dreamer made two calls after finalize",
			meta: { tokenBudget: { spent: 83, refusedCalls: 2 } },
		});
	});

	it("logs a swallowed finalize steer and the IDs of spared refusals", async () => {
		const logs = spyOn(loggerModule, "sessionLog").mockImplementation(() => {});
		try {
			const { child, run, issueCalls, queueSteer, refuse } =
				await budgetScript();
			issueCalls(81, "pending");
			queueSteer("handled");
			refuse("pending");
			issueCalls(1, "slipped");
			refuse("slipped");
			issueCalls(1, "post-1", "post-2");
			refuse("post-1");
			refuse("post-2");
			child.emitClose();
			expect(await run).toMatchObject({
				reason: "token_budget",
				meta: { tokenBudget: { refusedCalls: 2 } },
			});
			expect(
				logs.mock.calls.filter(([, message]) =>
					message.startsWith("Pi dreamer finalize:"),
				),
			).toEqual([
				[
					"subagent",
					"Pi dreamer finalize: steer was handled by an input extension",
				],
				[
					"subagent",
					"Pi dreamer finalize: refusal spared for a call issued before steer delivery was confirmed",
					{ toolCallId: "pending" },
				],
				[
					"subagent",
					"Pi dreamer finalize: refusal spared for a call issued before steer delivery was confirmed",
					{ toolCallId: "slipped" },
				],
			]);
		} finally {
			logs.mockRestore();
		}
	});
});

it.each([
	"stdout",
	"stderr",
] as const)("forwards child temperature decisions from %s once per model", async (channel) => {
	__temperatureTest.reset();
	const logged = spyOn(loggerModule, "sessionLog").mockImplementation(() => {});
	try {
		const child = createMockChild();
		const { runner } = runnerWith(child);
		const result = runner.run({
			...baseOptions,
			accountingSessionId: "sampling-session",
		});
		const notices = [
			{
				type: "mc_temperature",
				model: "openai-codex/gpt-6.1-sol",
				supported: null,
				source: "none",
			},
			{
				type: "mc_temperature",
				model: "openrouter/google/gemini-3.8-flash",
				supported: true,
				source: "catalog",
				entry: "openrouter/google/gemini-3.8-flash",
			},
			// Malformed notices are ignored rather than logged.
			{
				type: "mc_temperature",
				model: "x/y",
				supported: "yes",
				source: "host",
			},
			{
				type: "mc_temperature",
				model: "x/z",
				supported: true,
				source: "guess",
			},
		];
		for (let count = 0; count < 2; count++) {
			for (const notice of notices) {
				if (channel === "stdout") child.writeStdoutLine(notice);
				else child.writeStderr(`${JSON.stringify(notice)}\n`);
			}
		}
		child.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "ok" }],
					stopReason: "stop",
				},
			]),
		);
		child.emitClose(0);
		expect((await result).ok).toBe(true);
		const decisions = logged.mock.calls.filter(([, message]) =>
			String(message).startsWith("Subagent temperature"),
		);
		expect(decisions).toEqual([
			[
				"sampling-session",
				"Subagent temperature omitted for openai-codex/gpt-6.1-sol: no host or models.dev metadata",
			],
			[
				"sampling-session",
				"Subagent temperature sent for openrouter/google/gemini-3.8-flash: models.dev cache entry openrouter/google/gemini-3.8-flash says yes",
			],
		]);
	} finally {
		logged.mockRestore();
		__temperatureTest.reset();
	}
});

it("rescore spawns one tool-less child with explicit frozen sampling and no provenance-only bypass", async () => {
	const testDataDir = createTestTempDirFromPath(
		join(tmpdir(), "mc-pi-score-accounting-"),
	);
	const previousData = process.env.MAGIC_CONTEXT_TEST_DATA_DIR;
	const previousXdg = process.env.XDG_DATA_HOME;
	process.env.MAGIC_CONTEXT_TEST_DATA_DIR = testDataDir;
	process.env.XDG_DATA_HOME = testDataDir;
	closeDatabase();
	try {
		const child = createMockChild();
		const { runner, spawnImpl } = runnerWith(child);
		const resultPromise = runner.run({
			...baseOptions,
			agent: "rescore",
			model: "test/score",
			thinkingLevel: "low",
			temperature: 0,
			maxOutputTokens: 1234,
			accountingSessionId: "score-session",
			accountingSubagent: "rescore",
		});
		child.writeStdoutLine(
			agentEnd([
				{
					role: "assistant",
					content: [{ type: "text", text: "[]" }],
					stopReason: "stop",
				},
			]),
		);
		child.emitClose(0);
		expect((await resultPromise).ok).toBe(true);
		const [, argv, spawnOptions] = (spawnImpl.mock.calls as unknown[][])[0] as [
			string,
			string[],
			{ env: NodeJS.ProcessEnv },
		];
		expect(argv).toContain("--no-tools");
		expect(argv).toEqual(expect.arrayContaining(["--thinking", "low"]));
		expect(
			spawnOptions.env.MAGIC_CONTEXT_SUBAGENT_PROVENANCE_ONLY,
		).toBeUndefined();
		expect(spawnOptions.env.MAGIC_CONTEXT_HISTORIAN_TEMPERATURE).toBe("0");
		expect(spawnOptions.env.MAGIC_CONTEXT_HISTORIAN_MAX_OUTPUT_TOKENS).toBe(
			"1234",
		);
		expect(spawnImpl).toHaveBeenCalledTimes(1);
		const db = openDatabase();
		if (!db) throw new Error("Score accounting database unavailable");
		expect(getSubagentInvocations(db, "score-session")[0]?.subagent).toBe(
			"rescore",
		);
		expect(
			calibrateHistorianProviderPayload(
				{ generationConfig: {} },
				Number(spawnOptions.env.MAGIC_CONTEXT_HISTORIAN_TEMPERATURE),
				Number(spawnOptions.env.MAGIC_CONTEXT_HISTORIAN_MAX_OUTPUT_TOKENS),
			),
		).toMatchObject({
			generationConfig: { temperature: 0, maxOutputTokens: 1234 },
		});
	} finally {
		closeDatabase();
		if (previousData === undefined)
			delete process.env.MAGIC_CONTEXT_TEST_DATA_DIR;
		else process.env.MAGIC_CONTEXT_TEST_DATA_DIR = previousData;
		if (previousXdg === undefined) delete process.env.XDG_DATA_HOME;
		else process.env.XDG_DATA_HOME = previousXdg;
		rmSync(testDataDir, { recursive: true, force: true });
	}
});

it("score handoff stages the answer before subprocess cleanup but still waits for exit", async () => {
	const child = createMockChild();
	const { runner, spawnImpl } = runnerWith(child);
	let payload: string | undefined;
	let settled = false;
	const resultPromise = runner.run({
		...baseOptions,
		agent: "rescore",
		waitForExit: true,
		onResult(result) {
			if (result.ok) {
				const [, , options] = spawnImpl.mock.calls[0] as unknown as [
					string,
					string[],
					{ env: NodeJS.ProcessEnv },
				];
				expect(
					existsSync(
						requirePromptPath(options.env.MAGIC_CONTEXT_SUBAGENT_PROMPT_FILE),
					),
				).toBe(true);
				payload = result.assistantText;
			}
		},
	});
	resultPromise.then(() => {
		settled = true;
	});
	child.writeStdoutLine(
		agentEnd([
			{
				role: "assistant",
				content: [{ type: "text", text: "[]" }],
				stopReason: "stop",
			},
		]),
	);
	await nextTick();
	expect(payload).toBe("[]");
	expect(settled).toBe(false);
	child.emitClose(0);
	expect((await resultPromise).ok).toBe(true);
});

it("score abort keeps the runner pending until the subprocess really exits", async () => {
	const child = createMockChild();
	const { runner } = runnerWith(child);
	const controller = new AbortController();
	let settled = false;
	const resultPromise = runner.run({
		...baseOptions,
		agent: "rescore",
		waitForExit: true,
		signal: controller.signal,
	});
	resultPromise.then(() => {
		settled = true;
	});
	controller.abort();
	await nextTick();
	expect(child.killed).toBe(true);
	expect(settled).toBe(false);
	child.emitClose(null, "SIGTERM");
	expect(await resultPromise).toMatchObject({ ok: false, reason: "abort" });
});

for (const targetHarness of ["pi", "omp"] as const) {
	for (const agent of [
		"magic-context-historian",
		"dreamer-classifier",
		"dreamer-memory-mapper",
	]) {
		it(`${targetHarness} classifies Zen free-tier ${agent} failure without retaining the body`, async () => {
			__setPiHarnessKindForTesting(targetHarness);
			const root = createTestTempDirFromPath(join(tmpdir(), "mc-zen-refusal-"));
			const previous = process.env.MAGIC_CONTEXT_TEST_DATA_DIR;
			process.env.MAGIC_CONTEXT_TEST_DATA_DIR = root;
			closeDatabase();
			const child = createMockChild();
			const { runner, spawnImpl } = runnerWith(child, {
				invocation: { command: targetHarness, prefixArgs: [], targetHarness },
			});
			const progress: unknown[] = [];
			const logs = spyOn(loggerModule, "sessionLog").mockImplementation(
				() => {},
			);
			const raw = `403 {"type":"FreeTierError","message":"OpenCode's free tier can only be used from within OpenCode.","private":"PRIVATE_BODY_SENTINEL"}`;
			_resetFreeTierNoticesForTesting();
			const notices: FreeTierNotice[] = [];
			registerFreeTierNoticeSink("pi-test", (notice) => {
				notices.push(notice);
				return true;
			});
			try {
				const pending = runner.run({
					...baseOptions,
					agent,
					model: "opencode/free",
					accountingSessionId: "zen-refusal",
					onProgress: (event) => progress.push(event),
				});
				const args = (spawnImpl.mock.calls as unknown[][])[0]?.[1] as string[];
				const emptyTools = targetHarness === "omp" ? "--tools=" : "--no-tools";
				expect(args.includes(emptyTools)).toBe(
					agent !== "dreamer-memory-mapper",
				);
				expect(
					readFileSync(
						requirePromptPath(args[args.indexOf("--system-prompt") + 1]),
						"utf8",
					),
				).toBe(baseOptions.systemPrompt);
				child.writeStderr(raw.slice(0, 18));
				child.writeStderr(raw.slice(18));
				child.writeStdoutLine({
					type: "message_end",
					message: {
						role: "assistant",
						content: [],
						stopReason: "error",
						errorMessage: raw,
					},
				});
				child.writeStdoutLine(
					agentEnd([
						{
							role: "assistant",
							content: [],
							stopReason: "error",
							errorMessage: raw,
						},
					]),
				);
				child.emitClose(0);
				const result = await pending;
				expect(result).toMatchObject({
					ok: false,
					meta: {
						failureClass: "opencode_zen_free_tier",
						errorClass: "FreeTierError",
					},
				});
				if (result.ok) throw new Error("expected refused invocation");
				expect(result.error).toContain(
					`choose another ${agent.includes("historian") ? "historian" : "dreamer"} model for ${targetHarness === "omp" ? "Oh My Pi" : "Pi"}`,
				);
				const db = openDatabase();
				if (!db)
					throw new Error("Zen refusal accounting database did not open");
				const [row] = getSubagentInvocations(db, "zen-refusal");
				expect(row?.error).toBe(result.error);
				expect(row?.status).toBe("failed");
				expect(
					JSON.stringify({ result, progress, logs: logs.mock.calls, row }),
				).not.toContain("PRIVATE_BODY_SENTINEL");
				expect(
					logs.mock.calls.some((call) =>
						String(call[1]).includes("opencode_zen_free_tier"),
					),
				).toBe(true);
				// The person sees the refusal once, with this host's setting keys.
				expect(notices).toHaveLength(1);
				expect(notices[0]?.message).toContain(
					"opencode/free refuses Magic Context's background work on its free tier.",
				);
				expect(notices[0]?.message).toContain(
					`\`historian.${targetHarness}.model\``,
				);
				expect(JSON.stringify(notices)).not.toContain("PRIVATE_BODY_SENTINEL");
			} finally {
				_resetFreeTierNoticesForTesting();
				logs.mockRestore();
				closeDatabase();
				if (previous === undefined)
					delete process.env.MAGIC_CONTEXT_TEST_DATA_DIR;
				else process.env.MAGIC_CONTEXT_TEST_DATA_DIR = previous;
				rmSync(root, { recursive: true, force: true });
			}
		});
	}
}
