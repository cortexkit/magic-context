// Lifecycle tests against a real child process. The mock child in
// subagent-runner.test.ts cannot reproduce pipe ownership: a real `close`
// event waits until every process holding the child's stdout/stderr has let
// go, and only a real process tree shows that. The fake Pi here is a shell
// script that prints the same JSON event stream Pi print mode writes.
import { afterEach, describe, expect, it, jest, spyOn } from "bun:test";
import { type ChildProcess, spawn } from "node:child_process";
import { readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { Writable } from "node:stream";
import * as logger from "@magic-context/core/shared/logger";
import type { SubagentRunOptions } from "@magic-context/core/shared/subagent-runner";
import { createTestTempDirFromPath } from "../../plugin/src/shared/test-temp-dir";
import { PiSubagentRunner } from "./subagent-runner";

const isWindows = process.platform === "win32";

const tempDirs: string[] = [];
const grandchildPidFiles: string[] = [];
const realSetTimeout = setTimeout;
const realClearTimeout = clearTimeout;
const hostTurn = () => new Promise<void>((resolve) => setImmediate(resolve));

afterEach(() => {
	for (const pidFile of grandchildPidFiles.splice(0)) {
		try {
			const pid = Number(readFileSync(pidFile, "utf8").trim());
			if (Number.isInteger(pid) && pid > 0) process.kill(pid, "SIGKILL");
		} catch {
			// already gone
		}
	}
	for (const dir of tempDirs.splice(0)) {
		rmSync(dir, { recursive: true, force: true });
	}
});

/** `body` receives the script's private temp dir and returns the sh script body. */
function fakePi(body: (dir: string) => string) {
	const dir = createTestTempDirFromPath(join(tmpdir(), "mc-pi-real-child-"));
	tempDirs.push(dir);
	const script = join(dir, "fake-pi.sh");
	writeFileSync(script, `#!/bin/sh\n${body(dir)}\n`, { mode: 0o755 });
	const exited = Promise.withResolvers<NodeJS.Signals | null>();
	let child: ChildProcess | undefined;
	let closed = false;
	const signals: (NodeJS.Signals | number | undefined)[] = [];
	const runner = new PiSubagentRunner({
		invocation: {
			command: "/bin/sh",
			prefixArgs: [script],
			targetHarness: "pi",
		},
		// Use a separate pipe for the fixture's release command: the runner closes
		// stdin after writing the prompt, before the fixture reaches its gate.
		spawnImpl: (command, args, settings) => {
			const running = spawn(command, args, {
				...settings,
				stdio: ["pipe", "pipe", "pipe", "pipe"],
				windowsHide: true,
			});
			child = running;
			const kill = running.kill.bind(running);
			running.kill = (signal) => {
				signals.push(signal);
				return kill(signal);
			};
			running.once("exit", (_code, signal) => exited.resolve(signal));
			running.once("close", () => {
				closed = true;
			});
			return running;
		},
	});
	return {
		exited: exited.promise,
		closed: () => closed,
		signals,
		release() {
			(child?.stdio[3] as Writable).write("continue\n");
		},
		async run(test: (runner: PiSubagentRunner) => Promise<void>) {
			let watchdog: ReturnType<typeof setTimeout> | undefined;
			const stuck = new Promise<never>((_, reject) => {
				watchdog = realSetTimeout(
					() => reject(new Error("fake Pi handshake or settlement stalled")),
					20_000,
				);
			});
			jest.useFakeTimers({ doNotFake: ["setImmediate"] });
			try {
				await Promise.race([test(runner), stuck]);
			} finally {
				realClearTimeout(watchdog);
				if (child?.exitCode === null && child.signalCode === null)
					child.kill("SIGKILL");
				jest.useRealTimers();
			}
		},
	};
}

function jsonLine(event: unknown): string {
	// Single-quoted for sh; the events below never contain a single quote.
	return `printf '%s\\n' '${JSON.stringify(event)}'`;
}

const options: SubagentRunOptions = {
	agent: "historian",
	systemPrompt: "system guidance",
	userMessage: "summarize this session",
	timeoutMs: 60_000,
};

const marker = "PRIVATE-CHILD-MESSAGE-9d4c";

describe("PiSubagentRunner message on stdin", () => {
	for (const [label, userMessage] of [
		["short multiline", ` ${marker}\nsecond line\r\n`],
		["option-like", `--${marker}`],
		["non-ASCII", `${marker}: İstanbul 日本語 🐈`],
		["over 1 MiB", `${marker}\n${"abcé".repeat(220_000)}`],
		["empty", ""],
	]) {
		it(`sends the ${label} message only on stdin and closes it`, async () => {
			const dir = createTestTempDirFromPath(
				join(tmpdir(), "mc-pi-child-stdin-"),
			);
			tempDirs.push(dir);
			const script = join(dir, "read-message.mjs");
			const stdinPath = join(dir, "stdin.bin");
			const argvPath = join(dir, "argv.json");
			writeFileSync(
				script,
				`import { readFileSync, writeFileSync } from "node:fs";
const input = readFileSync(0);
writeFileSync(${JSON.stringify(stdinPath)}, input);
writeFileSync(${JSON.stringify(argvPath)}, JSON.stringify(process.argv.slice(2)));
const messages = [{ role: "assistant", content: [{ type: "text", text: "input read" }], stopReason: "stop" }];
if (input.length < 4096) messages.unshift({ role: "user", content: [{ type: "text", text: input.toString("utf8") }] });
console.log(JSON.stringify({ type: "agent_end", messages }));
`,
			);
			const log = spyOn(logger, "sessionLog").mockImplementation(() => {});
			try {
				for (const targetHarness of ["pi", "omp"] as const) {
					const runner = new PiSubagentRunner({
						invocation: {
							command: process.execPath,
							prefixArgs: [script],
							targetHarness,
						},
					});
					let spawnedArgs: readonly string[] | undefined;
					const result = await runner.run({
						...options,
						userMessage,
						onProgress: (event) => {
							if (event.type === "spawned") spawnedArgs = event.argv;
						},
					});
					expect(result).toMatchObject({
						ok: true,
						assistantText: "input read",
					});
					expect(spawnedArgs).toBeDefined();
					const argv = readFileSync(argvPath, "utf8");
					expect(JSON.parse(argv)).toEqual(spawnedArgs);
					expect(argv).not.toContain(marker);
					expect(spawnedArgs).not.toContain("");
					expect(readFileSync(stdinPath).equals(Buffer.from(userMessage))).toBe(
						true,
					);
				}
				const logs = JSON.stringify(log.mock.calls);
				expect(logs).toContain("subagent_telemetry");
				expect(logs).not.toContain(marker);
			} finally {
				log.mockRestore();
			}
		});
	}
});

function runObserved(runner: PiSubagentRunner, timeoutMs = options.timeoutMs) {
	const events = new Map<
		string,
		ReturnType<typeof Promise.withResolvers<void>>
	>();
	const event = (name: string) => {
		let observed = events.get(name);
		if (!observed) {
			observed = Promise.withResolvers<void>();
			events.set(name, observed);
		}
		return observed;
	};
	const result = runner.run({
		...options,
		timeoutMs,
		onProgress: (progress) => {
			if (progress.type === "raw_event" && progress.eventType)
				event(progress.eventType).resolve();
		},
	});
	return {
		result,
		waitFor: (name: string) =>
			Promise.race([
				event(name).promise,
				result.then(() => {
					throw new Error(`fake Pi run settled before ${name}`);
				}),
			]),
	};
}

describe.skipIf(isWindows)("PiSubagentRunner with a real child process", () => {
	it("settles after the final answer even when a grandchild still holds the pipes", async () => {
		// A user extension or MCP stdio server started by Pi inherits Pi's
		// stdout/stderr. It outlives Pi, so the pipes never reach EOF.
		const pi = fakePi((dir) => {
			const pidFile = join(dir, "grandchild.pid");
			const gate = join(dir, "grandchild-gate");
			grandchildPidFiles.push(pidFile);
			return [
				`mkfifo '${gate}' || exit 1`,
				// The grandchild inherits stdout and blocks opening a FIFO with no writer.
				`/bin/sh -c 'read ignored < "$1"' keep-pipes '${gate}' & echo $! > '${pidFile}'`,
				jsonLine({
					type: "message_end",
					message: {
						role: "assistant",
						content: [{ type: "text", text: "final answer" }],
						stopReason: "stop",
					},
				}),
				// Pi print mode sometimes idles after the final turn; the
				// runner's drain timer is what ends it.
				"read release <&3",
			].join("\n");
		});

		await pi.run(async (runner) => {
			const run = runObserved(runner);
			let result: Awaited<typeof run.result> | undefined;
			void run.result.then((value) => {
				result = value;
			});
			await run.waitFor("message_end");
			jest.advanceTimersByTime(2_000);
			expect(pi.signals).toEqual(["SIGTERM"]);
			expect(await pi.exited).toBe("SIGTERM");
			expect(pi.closed()).toBe(false);
			// 'exit' has happened and 'close' cannot happen until the grandchild
			// releases stdout. Drive the runner's pipe grace, not the grandchild.
			jest.advanceTimersByTime(1_000);
			await hostTurn();
			expect(result).toMatchObject({ ok: true, assistantText: "final answer" });
		});
	}, 30_000);

	it("lets Pi's own auto-retry land instead of killing it with the drain", async () => {
		const failed = {
			role: "assistant",
			content: [],
			stopReason: "error",
			errorMessage: '529 {"type":"overloaded_error"}',
		};
		const answered = {
			role: "assistant",
			content: [{ type: "text", text: "answer after retry" }],
			stopReason: "stop",
		};
		// Event order of Pi 0.83-0.87 print mode for one transient error
		// (agent-session.js: agent_end carries willRetry, then _prepareRetry
		// emits auto_retry_start and sleeps retry.baseDelayMs = 2000 ms before
		// the next attempt; auto_retry_end follows the successful message_end).
		const pi = fakePi(() =>
			[
				jsonLine({ type: "message_end", message: failed }),
				jsonLine({ type: "agent_end", messages: [failed], willRetry: true }),
				jsonLine({
					type: "auto_retry_start",
					attempt: 1,
					maxAttempts: 3,
					delayMs: 2000,
					errorMessage: failed.errorMessage,
				}),
				"read release <&3 || exit 1",
				jsonLine({ type: "message_start", message: { role: "assistant" } }),
				jsonLine({ type: "message_end", message: answered }),
				jsonLine({ type: "auto_retry_end", success: true, attempt: 1 }),
				jsonLine({
					type: "agent_end",
					messages: [failed, answered],
					willRetry: false,
				}),
				"exit 0",
			].join("\n"),
		);

		await pi.run(async (runner) => {
			const run = runObserved(runner);
			await run.waitFor("auto_retry_start");
			// Cross the cancelled drain deadline while the retry is held; only
			// then let the same child produce its successful terminal turn.
			jest.advanceTimersByTime(2_000);
			expect(pi.signals).toEqual([]);
			pi.release();
			expect(await run.result).toMatchObject({
				ok: true,
				assistantText: "answer after retry",
			});
		});
	}, 30_000);

	it("still bounds a retry by the run's hard timeout", async () => {
		const failed = {
			role: "assistant",
			content: [],
			stopReason: "error",
			errorMessage: "503 unavailable",
		};
		const pi = fakePi(() =>
			[
				jsonLine({ type: "message_end", message: failed }),
				"read release <&3 || exit 1",
				jsonLine({ type: "agent_end", messages: [failed], willRetry: true }),
				jsonLine({
					type: "auto_retry_start",
					attempt: 1,
					maxAttempts: 3,
					delayMs: 2000,
					errorMessage: failed.errorMessage,
				}),
				"read finish <&3",
			].join("\n"),
		);

		await pi.run(async (runner) => {
			const run = runObserved(runner, 3_000);
			await run.waitFor("message_end");
			jest.advanceTimersByTime(1_000);
			pi.release();
			await run.waitFor("auto_retry_start");
			// Retry began one second into the run; it must not buy a fresh budget.
			jest.advanceTimersByTime(1_999);
			expect(pi.signals).toEqual([]);
			jest.advanceTimersByTime(1);
			expect(pi.signals).toEqual(["SIGTERM"]);
			expect(await run.result).toMatchObject({ ok: false, reason: "timeout" });
			await pi.exited;
		});
	}, 30_000);
});
