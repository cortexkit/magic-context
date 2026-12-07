import { afterEach, describe, expect, it, spyOn } from "bun:test";
import { rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Worker } from "node:worker_threads";
import { updateSessionMeta } from "@magic-context/core/features/magic-context/storage";
import { resetEmergencyRecoveryRegistryForTest } from "@magic-context/core/features/magic-context/storage-meta-persisted";
import { resetLkgSlotsForTest } from "@magic-context/core/hooks/magic-context/lkg-slot";
import { withSqliteTransformPass } from "@magic-context/core/shared/sqlite";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";
import { startSqliteRetryClock } from "../../plugin/src/shared/sqlite-busy-test-support";
import { startGatedSqliteWriteLocker } from "../../plugin/src/shared/sqlite-write-locker-test-support";
import { createTestTempDirFromPath } from "../../plugin/src/shared/test-temp-dir";
import {
	clearContextHandlerSession,
	__test as contextHandlerInternals,
	registerPiContextHandler,
} from "./context-handler";
import { PI_CONTEXT_BUDGET } from "./pi-context-budget";
import { contextHost } from "./pi-context-host.test";
import { notePiLkgProviderUsage } from "./pi-lkg";
import { observePiWriterAdmission } from "./pi-writer-admission-test-support";
import {
	assistantMessage,
	createFakePi,
	createTestDb,
	fakeContext,
	userMessage,
} from "./test-utils.test";

// Explicit transactions and autocommit writes share a 2000 ms synchronous
// acquisition budget for later writes in the turn. The first session-meta write
// also has the shared 16.5 s yielding budget, after trying a valid LKG.
// Pi's 5000 ms connection setting must be restored after every bounded attempt.
const PRODUCTION_PI_BUSY_TIMEOUT_MS = 5000;
const flushWork = () => new Promise<void>((resolve) => setImmediate(resolve));

function holdWriter(path: string) {
	const state = new Int32Array(new SharedArrayBuffer(8));
	const errorBytes = new Uint8Array(new SharedArrayBuffer(4096));
	// These fixture checks need a synchronous rendezvous to distinguish locker
	// readiness from the main thread entering its deferred callbacks.
	const writer = new Worker(
		`const { workerData } = require('node:worker_threads');
		const { Database } = require('bun:sqlite');
		const state = new Int32Array(workerData.state);
		try {
			const db = new Database(workerData.path);
			db.exec('BEGIN IMMEDIATE');
			Atomics.store(state, 0, 1); Atomics.notify(state, 0);
			Atomics.wait(state, 1, 0);
			db.exec('COMMIT'); db.close();
			Atomics.store(state, 0, 2);
		} catch (error) {
			new Uint8Array(workerData.errorBytes).set(new TextEncoder().encode(String(error)).subarray(0, 4095));
			Atomics.store(state, 0, 3); Atomics.notify(state, 0);
			process.exitCode = 1;
		}`,
		{
			eval: true,
			workerData: {
				path,
				state: state.buffer,
				errorBytes: errorBytes.buffer,
			},
		},
	);
	let workerError: Error | undefined;
	writer.on("error", (error) => {
		workerError = error;
	});
	const exited = new Promise<number>((resolve) => writer.once("exit", resolve));
	const detail = () =>
		workerError?.message ??
		new TextDecoder().decode(errorBytes).replace(/\0.*$/s, "");
	Atomics.wait(state, 0, 0);
	if (Atomics.load(state, 0) !== 1) {
		void writer.terminate();
		throw new Error(`writer did not acquire lock: ${detail()}`);
	}
	return {
		isHeld: () => Atomics.load(state, 0) === 1,
		release: async () => {
			Atomics.store(state, 1, 1);
			Atomics.notify(state, 1);
			const code = await exited;
			if (code !== 0) throw new Error(`writer exit ${code}: ${detail()}`);
		},
	};
}

describe("Pi in-turn lock wait at the production busy timeout", () => {
	const tempDirs: string[] = [];
	const sessions = new Set<string>();

	afterEach(() => {
		for (const sessionId of sessions) clearContextHandlerSession(sessionId);
		sessions.clear();
		resetLkgSlotsForTest();
		resetEmergencyRecoveryRegistryForTest();
		for (const dir of tempDirs) rmSync(dir, { recursive: true, force: true });
		tempDirs.length = 0;
	});

	it("lock holder acquires before deferred writes and keeps a real SQLite writer lock", async () => {
		const dir = createTestTempDirFromPath(
			join(tmpdir(), "pi-production-timeout-"),
		);
		tempDirs.push(dir);
		const path = join(dir, "context.db");
		const db = createTestDb(path);
		db.exec("PRAGMA busy_timeout=0");
		let deferredRan = false;
		setImmediate(() => {
			deferredRan = true;
		});
		try {
			const writer = holdWriter(path);
			try {
				expect(deferredRan).toBe(false);
				expect(() => db.exec("BEGIN IMMEDIATE")).toThrow("database is locked");
				expect(writer.isHeld()).toBe(true);
			} finally {
				await writer.release();
			}
			db.exec("BEGIN IMMEDIATE; COMMIT");
			// Releasing the lock doesn't guarantee the event loop has reached the
			// check phase yet, so yield once before asserting the deferred work ran.
			await new Promise<void>((resolve) => setImmediate(resolve));
			expect(deferredRan).toBe(true);
		} finally {
			closeQuietly(db);
		}
	});

	it("lock holder reports a competing setup writer instead of losing the ready signal", () => {
		const dir = createTestTempDirFromPath(
			join(tmpdir(), "pi-production-timeout-"),
		);
		tempDirs.push(dir);
		const path = join(dir, "context.db");
		const db = createTestDb(path);
		try {
			db.exec("BEGIN IMMEDIATE");
			expect(() => holdWriter(path)).toThrow("database is locked");
			db.exec("COMMIT");
		} finally {
			closeQuietly(db);
		}
	});

	for (const mode of [
		"complete",
		"measured usage",
		"steady-state measured usage",
		"different-model usage",
		"missing tools API",
		"throwing system API",
		"oversized tools",
	] as const) {
		it(`a production-timeout busy turn ${mode === "complete" ? "replays its last served prefix and new tail" : mode === "different-model usage" ? "ignores different-model usage and replays" : `refuses ${mode}`}`, async () => {
			const dir = createTestTempDirFromPath(
				join(tmpdir(), "pi-production-timeout-"),
			);
			tempDirs.push(dir);
			const path = join(dir, "context.db");
			let entered = Promise.withResolvers<void>();
			const sessionId = `pi-envelope-${mode}`;
			sessions.add(sessionId);
			const host = contextHost();
			const fake = createFakePi();
			Object.assign(fake.pi, host.api, { getAllTools: () => [] });
			const logs: string[] = [];
			let probe: ReturnType<typeof observePiWriterAdmission> | undefined;
			let opened: ReturnType<typeof createTestDb> | undefined;
			let restoreLog: (() => void) | undefined;
			try {
				probe = observePiWriterAdmission(() => entered.resolve());
				const db = createTestDb(path);
				opened = db;
				restoreLog = contextHandlerInternals.setLkgRecoveryLogObserverForTests(
					(line) => logs.push(line),
				);
				updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });
				db.exec(`PRAGMA busy_timeout=${PRODUCTION_PI_BUSY_TIMEOUT_MS}`);
				registerPiContextHandler(fake.pi as never, { db });
				const handler = fake.handlers.get("context");
				const raw = [userMessage("last served prefix", 1)];
				const ctx = fakeContext(sessionId, dir, ["entry-1"], raw);
				Object.assign(ctx, {
					model: {
						provider: "openai-codex",
						id: "gpt-5.6-sol",
						contextWindow: 272000,
						maxTokens: 68000,
					},
					getSystemPrompt: () => "Complete current system prompt.",
				});
				const first = await host.emit(handler as never, raw, ctx);
				expect(host.controller.signal.aborted).toBe(false);
				await new Promise<void>((resolve) => setImmediate(resolve));
				if (mode === "steady-state measured usage") {
					const unchangedRaw = [userMessage("last served prefix", 1)];
					const unchangedCtx = fakeContext(
						sessionId,
						dir,
						["entry-1"],
						unchangedRaw,
					);
					Object.assign(unchangedCtx, {
						model: ctx.model,
						getSystemPrompt: ctx.getSystemPrompt,
					});
					expect(
						await host.emit(handler as never, unchangedRaw, unchangedCtx),
					).toEqual(first);
					await new Promise<void>((resolve) => setImmediate(resolve));
				}
				const secondRaw = [
					userMessage("last served prefix", 1),
					assistantMessage("new tail", 2),
				];
				if (
					mode === "measured usage" ||
					mode === "steady-state measured usage" ||
					mode === "different-model usage"
				) {
					Object.assign(secondRaw[1], {
						provider: "openai-codex",
						model:
							mode === "different-model usage"
								? "different-model"
								: "gpt-5.6-sol",
						timestamp: Date.now() + 1,
						stopReason: "stop",
						usage: {
							input: 300000,
							cacheRead: 0,
							cacheWrite: 0,
							output: 10,
							totalTokens: 300010,
						},
					});
					expect(
						notePiLkgProviderUsage(sessionId, "entry-1", secondRaw[1]),
					).toBe(mode !== "different-model usage");
				}
				const secondCtx = fakeContext(
					sessionId,
					dir,
					["entry-1", "entry-2"],
					secondRaw,
				);
				Object.assign(secondCtx.sessionManager, {
					getEntry: (id: string) =>
						id === "entry-2"
							? {
									id,
									parentId: "entry-1",
									type: "message",
									message: secondRaw[1],
								}
							: undefined,
				});
				Object.assign(secondCtx, {
					model: ctx.model,
					getSystemPrompt: ctx.getSystemPrompt,
				});
				if (mode === "missing tools API")
					Object.assign(fake.pi, { getAllTools: undefined });
				if (mode === "throwing system API")
					Object.assign(secondCtx, {
						getSystemPrompt: () => {
							throw new Error("unavailable system prompt");
						},
					});
				if (mode === "oversized tools")
					Object.assign(fake.pi, {
						getAllTools: () => [
							{
								name: "huge",
								description: "word ".repeat(220000),
								parameters: { type: "object", properties: {} },
							},
						],
					});
				await flushWork();
				probe.timeouts.length = 0;
				probe.busyTimeouts.length = 0;
				entered = Promise.withResolvers<void>();
				const tags = () =>
					db.prepare("SELECT * FROM tags WHERE session_id=?").all(sessionId);
				const before = tags();
				const writer = await withSqliteTransformPass(() =>
					startGatedSqliteWriteLocker(path),
				);
				const clock = startSqliteRetryClock();
				const jitter = spyOn(Math, "random").mockReturnValue(0.5);
				try {
					let settled = false;
					const pending = host
						.emit(handler as never, secondRaw, secondCtx)
						.then((value) => {
							settled = true;
							return value;
						});
					await Promise.race([entered.promise, pending]);
					await flushWork();
					expect(probe.timeouts).toEqual([25]);
					const replayable =
						mode === "complete" || mode === "different-model usage";
					if (!replayable) {
						await clock.advance(500);
						for (let retry = 0; retry < 15; retry++) await clock.advance(1000);
						await clock.advance(999);
						expect(performance.now()).toBe(PI_CONTEXT_BUDGET.writerMs - 1);
						expect(settled).toBe(false);
						expect(probe.timeouts).toEqual(Array(17).fill(25));
						expect(tags()).toEqual(before);
						await clock.advance(1);
						await flushWork();
						expect(probe.timeouts).toEqual([...Array(17).fill(25), 0]);
					}
					expect(settled).toBe(true);
					expect(probe.busyTimeouts).toEqual(probe.timeouts);
					expect(performance.now()).toBe(
						replayable ? 0 : PI_CONTEXT_BUDGET.writerMs,
					);
					expect(performance.now()).toBeLessThan(PI_CONTEXT_BUDGET.outcomeMs);
					expect(tags()).toEqual(before);
					const served = await pending;
					if (mode === "complete" || mode === "different-model usage") {
						expect(logs.join("\n")).toContain("LKG replay served");
						expect(served).toEqual([...first, secondRaw[1]]);
						expect(host.controller.signal.aborted).toBe(false);
					} else host.assertRefused(served, secondRaw);
					if (
						mode === "measured usage" ||
						mode === "steady-state measured usage"
					)
						expect(logs.join("\n")).toContain(
							"lkg_fit_basis=provider_input measured_input=300000",
						);
					if (mode === "different-model usage")
						expect(logs.join("\n")).toContain("lkg_fit_basis=host_metadata");
					expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({
						timeout: PRODUCTION_PI_BUSY_TIMEOUT_MS,
					});
				} finally {
					jitter.mockRestore();
					clock.restore();
					writer.release();
					expect(await writer.exited).toBe(0);
				}
				Object.assign(fake.pi, { getAllTools: () => [] });
				const retryHost = contextHost();
				expect(await retryHost.emit(handler as never, raw, ctx)).toEqual(first);
				expect(retryHost.controller.signal.aborted).toBe(false);
			} finally {
				restoreLog?.();
				if (opened) closeQuietly(opened);
				probe?.restore();
			}
		}, 30000);
	}

	it("waits through multiple busy retries and serves a managed first turn after the writer exits", async () => {
		const dir = createTestTempDirFromPath(
			join(tmpdir(), "pi-production-timeout-"),
		);
		tempDirs.push(dir);
		const path = join(dir, "context.db");
		let entered = Promise.withResolvers<void>();
		let probe: ReturnType<typeof observePiWriterAdmission> | undefined;
		let opened: ReturnType<typeof createTestDb> | undefined;
		try {
			probe = observePiWriterAdmission(() => entered.resolve());
			const db = createTestDb(path);
			opened = db;
			const sessionId = "pi-production-timeout";
			sessions.add(sessionId);
			updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });
			db.exec(`PRAGMA busy_timeout=${PRODUCTION_PI_BUSY_TIMEOUT_MS}`);
			const host = contextHost();
			const fake = createFakePi();
			Object.assign(fake.pi, host.api);
			registerPiContextHandler(fake.pi as never, { db });
			const handler = fake.handlers.get("context");
			probe.timeouts.length = 0;
			probe.busyTimeouts.length = 0;
			entered = Promise.withResolvers<void>();
			const writer = await startGatedSqliteWriteLocker(path);
			const clock = startSqliteRetryClock();
			const jitter = spyOn(Math, "random").mockReturnValue(0.5);
			try {
				const raw = [userMessage("first turn", 1)];
				const ctx = fakeContext(sessionId, dir, ["entry-1"], raw);
				let settled = false;
				const pending = host.emit(handler as never, raw, ctx).then((value) => {
					settled = true;
					return value;
				});
				await Promise.race([entered.promise, pending]);
				await flushWork();
				expect(probe.timeouts).toEqual([25]);
				await clock.advance(500);
				await clock.advance(1000);
				await clock.advance(1000);
				await clock.advance(999);
				expect(settled).toBe(false);
				expect(probe.timeouts).toEqual([25, 25, 25, 25]);
				expect(probe.busyTimeouts).toEqual([25, 25, 25, 25]);
				expect(
					db.prepare("SELECT * FROM tags WHERE session_id=?").all(sessionId),
				).toEqual([]);
				writer.release();
				expect(await writer.exited).toBe(0);
				await clock.advance(1);
				await flushWork();
				expect(settled).toBe(true);
				expect(probe.timeouts.slice(0, 5)).toEqual([25, 25, 25, 25, 25]);
				const served = await pending;
				expect(host.controller.signal.aborted).toBe(false);
				expect(host.entries).toHaveLength(0);
				expect(JSON.stringify(served)).toContain("§1§ first turn");
				expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({
					timeout: PRODUCTION_PI_BUSY_TIMEOUT_MS,
				});
			} finally {
				jitter.mockRestore();
				clock.restore();
				writer.release();
				expect(await writer.exited).toBe(0);
			}
		} finally {
			if (opened) closeQuietly(opened);
			probe?.restore();
		}
	}, 30000);
});
