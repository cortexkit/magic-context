import { expect, spyOn, test } from "bun:test";
import { join } from "node:path";
import { createTestTempDir } from "@magic-context/core/shared/test-temp-dir";
import { startSqliteRetryClock } from "../../plugin/src/shared/sqlite-busy-test-support";
import { startGatedSqliteWriteLocker } from "../../plugin/src/shared/sqlite-write-locker-test-support";
import {
	__test,
	clearContextHandlerSession,
	registerPiContextHandler,
} from "./context-handler";
import { PI_CONTEXT_BUDGET, PiContextBudget } from "./pi-context-budget";
import { __setPiHarnessKindForTesting } from "./pi-harness-kind";
import { observePiWriterAdmission } from "./pi-writer-admission-test-support";
import {
	createFakePi,
	createTestDb,
	fakeContext,
	type PiMessage,
	textOf,
	userMessage,
} from "./test-utils.test";

const flush = () => new Promise<void>((done) => setImmediate(done));

for (const held of [false, true]) {
	test(
		held
			? "writer admission and emergency historian share one pass cutoff before OMP's deadline"
			: "an emergency historian that completes within the pass allowance serves managed context",
		async () => {
			__setPiHarnessKindForTesting("omp");
			const fixture = createTestTempDir("pi-writer-and-historian-");
			const path = join(fixture.dir, "context.db");
			const sessionId = `writer-and-historian-${held}`;
			let acquiring = Promise.withResolvers<void>();
			const history = Promise.withResolvers<void>();
			const joining = Promise.withResolvers<void>();
			const elapsed = PiContextBudget.prototype.elapsed;
			let probe: ReturnType<typeof observePiWriterAdmission> | undefined;
			let opened: ReturnType<typeof createTestDb> | undefined;
			let restoreJoinStage: (() => void) | undefined;
			let restoreHistory: (() => void) | undefined;
			let locker:
				| Awaited<ReturnType<typeof startGatedSqliteWriteLocker>>
				| undefined;
			let clock: ReturnType<typeof startSqliteRetryClock> | undefined;
			let jitter: ReturnType<typeof spyOn<typeof Math, "random">> | undefined;
			try {
				probe = observePiWriterAdmission(() => acquiring.resolve());
				const db = createTestDb(path);
				opened = db;
				const joinStage = spyOn(
					PiContextBudget.prototype,
					"elapsed",
				).mockImplementation(function (this: PiContextBudget) {
					if (this.stage === "emergency historian") joining.resolve();
					return elapsed.call(this);
				});
				restoreJoinStage = () => joinStage.mockRestore();
				restoreHistory = __test.setInFlightHistorianForTests(
					sessionId,
					history.promise,
				);
				const raw = [userMessage("request at emergency pressure", 1)];
				const fake = createFakePi();
				const refusals: string[] = [];
				Object.assign(fake.pi, {
					appendEntry: (_type: string, data: { message: string }) =>
						refusals.push(data.message),
				});
				registerPiContextHandler(fake.pi as never, { db });
				const handler = fake.handlers.get("context");
				if (!handler) throw new Error("context handler missing");
				let aborts = 0;
				const ctx = {
					...fakeContext(sessionId, fixture.dir, ["u1"], raw),
					abort: () => {
						aborts++;
					},
					getContextUsage: () => ({
						tokens: 960000,
						percent: 96,
						contextWindow: 1000000,
					}),
				};
				if (held) locker = await startGatedSqliteWriteLocker(path);
				clock = startSqliteRetryClock();
				jitter = spyOn(Math, "random").mockReturnValue(0.5);
				acquiring = Promise.withResolvers<void>();
				probe.timeouts.length = 0;
				let settled = false;
				const pending = (
					handler({ messages: raw } as never, ctx as never) as Promise<{
						messages: PiMessage[];
					}>
				).finally(() => {
					settled = true;
				});
				void pending.catch(() => {});
				if (locker) {
					await Promise.race([acquiring.promise, pending]);
					await flush();
					expect(probe.timeouts).toEqual([25]);
					await clock.advance(500);
					for (let retry = 0; retry < 14; retry++) await clock.advance(1000);
					await clock.advance(999);
					expect(probe.timeouts).toEqual(Array(16).fill(25));
					expect(probe.busyTimeouts).toEqual(probe.timeouts);
					expect(
						db
							.prepare("SELECT * FROM session_meta WHERE session_id=?")
							.get(sessionId),
					).toBeNull();
					locker.release();
					expect(await locker.exited).toBe(0);
					await clock.advance(1);
				}
				await Promise.race([joining.promise, pending]);
				await flush();
				expect(settled).toBe(false);
				expect(performance.now()).toBe(held ? 15500 : 0);
				if (held) {
					expect(probe.timeouts.slice(0, 17)).toEqual(Array(17).fill(25));
					await clock.advance(PI_CONTEXT_BUDGET.workMs - performance.now() - 1);
					await flush();
					expect(settled).toBe(false);
					expect(aborts).toBe(0);
					await clock.advance(1);
					await flush();
					expect(settled).toBe(true);
					expect(aborts).toBe(1);
					expect(refusals[0]).toContain(
						`elapsed=${PI_CONTEXT_BUDGET.workMs}ms`,
					);
					expect(performance.now()).toBeLessThan(PI_CONTEXT_BUDGET.outcomeMs);
					expect(PI_CONTEXT_BUDGET.outcomeMs).toBeLessThan(
						PI_CONTEXT_BUDGET.hostDeadlineMs,
					);
					expect(textOf((await pending).messages[0])).not.toContain("§");
					expect(
						db.prepare("SELECT * FROM tags WHERE session_id=?").all(sessionId),
					).toEqual([]);
				}
				history.resolve();
				restoreHistory();
				const served = held
					? ((await handler(
							{ messages: raw } as never,
							{ ...ctx, getContextUsage: () => undefined } as never,
						)) as { messages: PiMessage[] })
					: await pending;
				expect(aborts).toBe(held ? 1 : 0);
				expect(textOf(served.messages[0])).toContain("§");
			} finally {
				history.resolve();
				jitter?.mockRestore();
				clock?.restore();
				locker?.release();
				restoreHistory?.();
				restoreJoinStage?.();
				probe?.restore();
				if (locker) expect(await locker.exited).toBe(0);
				clearContextHandlerSession(sessionId);
				opened?.close();
				fixture.cleanup();
				__setPiHarnessKindForTesting(undefined);
			}
		},
	);
}
