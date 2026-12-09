import { afterEach, expect, spyOn, test } from "bun:test";
import { basename, join } from "node:path";
import {
	getSlot,
	resetLkgSlotsForTest,
} from "@magic-context/core/hooks/magic-context/lkg-slot";
import { createTestTempDir } from "@magic-context/core/shared/test-temp-dir";
import { startSqliteRetryClock } from "../../plugin/src/shared/sqlite-busy-test-support";
import { startGatedSqliteWriteLocker } from "../../plugin/src/shared/sqlite-write-locker-test-support";
import {
	assertPiRefusedDispatch,
	piBlockedDispatches,
	registerPiGuardedContext,
} from "./__tests__/dispatch-probe";
import {
	__test,
	clearContextHandlerSession,
	registerPiContextHandler,
} from "./context-handler";
import * as historyBoundary from "./history-boundary-repair-pi";
import { PI_CONTEXT_BUDGET, type PiContextBudget } from "./pi-context-budget";
import { __setPiHarnessKindForTesting } from "./pi-harness-kind";
import { observePiWriterAdmission } from "./pi-writer-admission-test-support";
import { getPiServedTagNumbers } from "./served-array-ledger";
import {
	createFakePi,
	createTestDb,
	fakeContext,
	textOf,
	userMessage,
} from "./test-utils.test";

function dispatchHarness() {
	__setPiHarnessKindForTesting("omp");
	const handlers = new Map<string, (...args: unknown[]) => unknown>();
	const refusals: string[] = [];
	let budget!: PiContextBudget;
	const pi = {
		on: (name: string, fn: (...args: unknown[]) => unknown) =>
			handlers.set(name, fn),
		appendEntry: (_name: string, data: { message: string }) =>
			refusals.push(data.message),
	};
	registerPiGuardedContext(pi as never, async (event, _ctx, pass) => {
		budget = pass;
		return { messages: event.messages };
	});
	let aborts = 0;
	const ctx = {
		...fakeContext("combined-dispatch"),
		ui: { notify: () => undefined },
		abort: () => aborts++,
	};
	return {
		ctx,
		refusals,
		get budget() {
			return budget;
		},
		get stops() {
			return aborts + piBlockedDispatches(ctx);
		},
		invoke: (name: string, event: unknown) => {
			const handler = handlers.get(name);
			if (!handler) throw new Error(`missing ${name} handler`);
			return handler(event, ctx);
		},
	};
}

afterEach(() => __setPiHarnessKindForTesting(undefined));

test("combined review: a completed managed receipt survives delayed provider retries", async () => {
	const h = dispatchHarness();
	h.invoke("agent_start", {});
	await h.invoke("context", { messages: [userMessage("managed", 1)] });
	expect(h.budget.completed).toBe(true);
	h.invoke("before_provider_request", {
		payload: { messages: [userMessage("managed", 1)] },
	});
	expect(h.stops).toBe(0);
	// Provider backoff does not restart context preparation. Its completed result
	// remains managed even when the next payload attempt is more than 25s later.
	h.budget.elapsed = () => 26_000;
	h.invoke("before_provider_request", {
		payload: { messages: [userMessage("managed", 1)] },
	});
	expect(h.refusals).toEqual([]);
	expect(h.stops).toBe(0);
});

test("combined review control: an unfinished receipt is refused at dispatch", () => {
	const h = dispatchHarness();
	h.invoke("agent_start", {});
	h.invoke("before_provider_request", { payload: undefined });
	expect(h.refusals).toHaveLength(1);
	expect(h.stops).toBe(1);
});

const sideReminder =
	"<system-reminder>\nEphemeral side-channel turn; reuses current conversation context.\nTool catalog attached only to keep prompt cache warm; tools NOT available this turn.\nDo NOT emit tool calls; reply plain text only. Tool calls discarded without execution.\n</system-reminder>";

// The session latch disables receipt enforcement after a verified side context.
// Oh My Pi (OMP) 18.8.6 runner.ts:1993-2004,2052-2065 withholds the side request's
// cancellation signal from context and payload hooks. runEphemeralTurn
// (agent-session.ts:10943-11121) emits no side completion event. A main agent_end
// therefore cannot justify clearing the latch: the session-wide abort could
// cancel a side retry still running. Retain this expected failure until the host
// supplies IDs distinguishing main and side requests, or side completion events.
test.failing("combined review: a previous side context must not authorize a later unmanaged main request", async () => {
	const h = dispatchHarness();
	h.invoke("agent_start", {});
	await h.invoke("context", {
		messages: [
			{
				role: "developer",
				attribution: "agent",
				content: sideReminder,
				timestamp: 1,
			},
			{ ...userMessage("side prompt", 2), attribution: "agent" },
		],
	});
	h.invoke("agent_end", {});
	h.invoke("agent_start", {});
	// OMP may dispatch after a mandatory context callback timed out without
	// returning. The prior turn's side-channel classification is not a receipt.
	h.invoke("before_provider_request", {
		payload: { messages: [{ role: "user", content: "unmanaged main" }] },
	});
	expect(h.refusals).toHaveLength(1);
	expect(h.stops).toBe(1);
});

test("a held writer exhausts admission before OMP's context deadline", async () => {
	__setPiHarnessKindForTesting("omp");
	const { dir, cleanup } = createTestTempDir("combined-held-writer-");
	const path = join(dir, "context.db");
	let entered = Promise.withResolvers<void>();
	// Serving the retry records tag numbers in a file keyed by session ID. Give
	// each repetition a new key so it cannot load a prior run's record.
	const sessionId = basename(dir);
	const raw = [userMessage("request behind a held writer", 1)];
	const history = Promise.withResolvers<void>();
	let probe: ReturnType<typeof observePiWriterAdmission> | undefined;
	let opened: ReturnType<typeof createTestDb> | undefined;
	let restoreHistory: (() => void) | undefined;
	try {
		probe = observePiWriterAdmission(() => entered.resolve());
		const db = createTestDb(path);
		opened = db;
		restoreHistory = __test.setInFlightHistorianForTests(
			sessionId,
			history.promise,
		);
		const fake = createFakePi();
		registerPiContextHandler(fake.pi as never, { db });
		const ctx = {
			...fakeContext(sessionId, dir, ["u1"], raw),
			getContextUsage: () => ({
				tokens: 960000,
				percent: 96,
				contextWindow: 1000000,
			}),
		};
		const handler = fake.handlers.get("context");
		if (!handler) throw new Error("context handler missing");
		const holder = await startGatedSqliteWriteLocker(path);
		const clock = startSqliteRetryClock();
		const jitter = spyOn(Math, "random").mockReturnValue(0.5);
		entered = Promise.withResolvers<void>();
		probe.timeouts.length = 0;
		const flush = () => new Promise<void>((done) => setImmediate(done));
		try {
			let settled = false;
			const pending = Promise.resolve(
				handler({ messages: raw } as never, ctx as never),
			)
				.then(
					() => null,
					(reason: unknown) => reason,
				)
				.finally(() => {
					settled = true;
				});
			await Promise.race([entered.promise, pending]);
			await flush();
			expect(probe.timeouts).toEqual([25]);
			await clock.advance(500);
			for (let retry = 0; retry < 15; retry++) await clock.advance(1000);
			await clock.advance(999);
			expect(settled).toBe(false);
			expect(probe.timeouts).toEqual(Array(17).fill(25));
			await clock.advance(1);
			await flush();
			expect(settled).toBe(true);
			expect(String(await pending)).toContain("storage is busy");
			expect(probe.timeouts).toEqual([...Array(17).fill(25), 0]);
			expect(probe.busyTimeouts).toEqual(probe.timeouts);
			expect(performance.now()).toBe(PI_CONTEXT_BUDGET.writerMs);
			expect(performance.now()).toBeLessThan(PI_CONTEXT_BUDGET.outcomeMs);
			expect(PI_CONTEXT_BUDGET.outcomeMs).toBeLessThan(
				PI_CONTEXT_BUDGET.hostDeadlineMs,
			);
			expect(
				db.prepare("SELECT * FROM tags WHERE session_id=?").all(sessionId),
			).toEqual([]);
			expect(getSlot(sessionId)).toBeUndefined();
			expect(getPiServedTagNumbers(sessionId).size).toBe(0);
		} finally {
			jitter.mockRestore();
			clock.restore();
			holder.release();
			expect(await holder.exited).toBe(0);
		}
		history.resolve();
		restoreHistory?.();
		const served = (await handler(
			{ messages: raw } as never,
			fakeContext(sessionId, dir, ["u1"], raw) as never,
		)) as { messages: typeof raw };
		expect(textOf(served.messages[0])).toContain("§");
	} finally {
		history.resolve();
		restoreHistory?.();
		clearContextHandlerSession(sessionId);
		resetLkgSlotsForTest();
		opened?.close();
		probe?.restore();
		cleanup();
	}
});

test("combined review: expired cold auto-search must not freeze an unserved skip", async () => {
	const { spyOn } = await import("bun:test");
	const snapshots = await import(
		"@magic-context/core/features/magic-context/memory/embedding"
	);
	const { guardSqliteTransformPass, withSqliteTransformPass } = await import(
		"@magic-context/core/shared/sqlite"
	);
	const { wasAutoSearchSkipped } = await import(
		"@magic-context/core/hooks/magic-context/auto-search-deadline"
	);
	const { getAutoSearchHintDecisions } = await import(
		"@magic-context/core/features/magic-context/storage"
	);
	const { createTestDb } = await import("./test-utils.test");
	const { runAutoSearchHintForPi, clearAutoSearchForPiSession } = await import(
		"./auto-search-pi"
	);
	const { PiContextBudget } = await import("./pi-context-budget");
	const db = createTestDb();
	const sessionId = "combined-cold-search";
	let now = 0;
	const budget = new PiContextBudget(0, () => now);
	const snapshot = spyOn(
		snapshots,
		"getProjectEmbeddingSnapshot",
	).mockImplementation(() => {
		// Simulate cold search preparation crossing the outcome deadline. SQLite
		// blocks the hint row, but the in-memory skipped-turn cache must also stay
		// empty: otherwise a retry of this unserved user turn will not search.
		now = 26000;
		return null;
	});
	try {
		const pending = withSqliteTransformPass(() => {
			guardSqliteTransformPass({
				assert: budget.assert,
				remainingMs: () => budget.remainingWork(),
			});
			return runAutoSearchHintForPi({
				sessionId,
				db,
				messages: [userMessage("Explain writer admission for this fixture", 1)],
				entryIds: ["u1"],
				options: {
					enabled: true,
					projectPath: "github.com/example/combined",
					scoreThreshold: 0.5,
					minPromptChars: 10,
				},
				passGuard: { assert: budget.assert, wait: budget.wait },
			});
		});
		await expect(pending).rejects.toThrow();
		expect(getAutoSearchHintDecisions(db, sessionId)).toEqual([]);
		expect(wasAutoSearchSkipped(db, sessionId, "u1")).toBe(false);
	} finally {
		snapshot.mockRestore();
		clearAutoSearchForPiSession(sessionId);
		db.close();
	}
});

function overdueBranchFixture() {
	__setPiHarnessKindForTesting("omp");
	const db = createTestDb();
	const sessionId = "combined-overdue-branch";
	const fake = createFakePi();
	registerPiContextHandler(fake.pi as never, { db });
	const raw = [userMessage("branch projection stall", 1)];
	const ctx = fakeContext(sessionId, process.cwd(), ["u1"], raw);
	const readBranch = ctx.sessionManager.getBranch;
	const clock = startSqliteRetryClock();
	const branch = spyOn(ctx.sessionManager, "getBranch").mockImplementation(
		() => {
			// A synchronous host call cannot yield to the deadline timer. Advance the
			// monotonic clock without awaiting or running a real host stall.
			clock.elapse(PI_CONTEXT_BUDGET.hostDeadlineMs + 1);
			return readBranch();
		},
	);
	return {
		db,
		sessionId,
		raw,
		branch,
		invoke(name: string, event: unknown) {
			const handler = fake.handlers.get(name);
			if (!handler) throw new Error(`${name} handler missing`);
			return handler(event as never, ctx as never);
		},
		close() {
			clock.restore();
			branch.mockRestore();
			clearContextHandlerSession(sessionId);
			db.close();
		},
	};
}

test("an over-deadline synchronous branch projection refuses at the first checkpoint after returning", async () => {
	const h = overdueBranchFixture();
	const repair = spyOn(historyBoundary, "repairPiHistoryBoundary");
	try {
		const before = structuredClone(h.raw);
		await expect(
			Promise.resolve(h.invoke("context", { messages: h.raw })),
		).rejects.toThrow("stage=branch projection");
		expect(h.branch).toHaveBeenCalledTimes(1);
		expect(repair).not.toHaveBeenCalled();
		expect(
			h.db.prepare("SELECT * FROM tags WHERE session_id=?").all(h.sessionId),
		).toEqual([]);
		expect(
			h.db
				.prepare("SELECT * FROM session_meta WHERE session_id=?")
				.get(h.sessionId),
		).toBeNull();
		expect(h.raw).toEqual(before);
		expect(getSlot(h.sessionId)).toBeUndefined();
	} finally {
		repair.mockRestore();
		h.close();
	}
});

test("OMP dispatch cannot send a request after synchronous branch projection outlasts the host deadline", async () => {
	const h = overdueBranchFixture();
	try {
		h.invoke("agent_start", {});
		await expect(
			Promise.resolve(h.invoke("context", { messages: h.raw })),
		).rejects.toThrow("stage=branch projection");
		assertPiRefusedDispatch(
			h.invoke("before_provider_request", { payload: { messages: h.raw } }),
			"Magic Context",
		);
	} finally {
		h.close();
	}
});
