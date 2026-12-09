import { expect, spyOn, test } from "bun:test";
import { rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import * as sqlite from "@magic-context/core/shared/sqlite";
import { Database } from "@magic-context/core/shared/sqlite";
import { sessionMetaFixtureRow } from "../../plugin/src/features/magic-context/__tests__/session-meta-fixture";
import * as identities from "../../plugin/src/features/magic-context/memory/session-identity-decision";
import {
	observeSqliteBusy,
	startSqliteRetryClock,
} from "../../plugin/src/shared/sqlite-busy-test-support";
import {
	startGatedSqliteLocker,
	startGatedSqliteWriteLocker,
} from "../../plugin/src/shared/sqlite-write-locker-test-support";
import { createTestTempDirFromPath } from "../../plugin/src/shared/test-temp-dir";
import {
	clearContextHandlerSession,
	registerPiContextHandler,
} from "./context-handler";
import { PI_CONTEXT_BUDGET, PiContextBudget } from "./pi-context-budget";
import { observePiWriterAdmission } from "./pi-writer-admission-test-support";
import {
	createPiTagSnapshotReader,
	ensurePiTagSnapshotReady,
} from "./tag-snapshot-pi";
import {
	createFakePi,
	createTestDb,
	fakeContext,
	userMessage,
} from "./test-utils.test";

const flush = () => new Promise<void>((complete) => setImmediate(complete));

async function withWriterFixture(
	run: (
		db: ReturnType<typeof createTestDb>,
		dir: string,
		start: (beforeBackoff: () => void) => Promise<{
			clock: ReturnType<typeof startSqliteRetryClock>;
			timeouts: number[];
			busyTimeouts: number[];
			release: () => Promise<void>;
		}>,
	) => Promise<void>,
) {
	const dir = createTestTempDirFromPath(join(tmpdir(), "pi-writer-wait-"));
	const path = join(dir, "context.db");
	let beforeBackoff = () => {};
	let probeToRestore: ReturnType<typeof observePiWriterAdmission> | undefined;
	let opened: ReturnType<typeof createTestDb> | undefined;
	let holder:
		| Awaited<ReturnType<typeof startGatedSqliteWriteLocker>>
		| undefined;
	let clock: ReturnType<typeof startSqliteRetryClock> | undefined;
	let jitter: ReturnType<typeof spyOn<typeof Math, "random">> | undefined;
	const release = async () => {
		holder?.release();
		if (holder) expect(await holder.exited).toBe(0);
	};
	try {
		const probe = observePiWriterAdmission(undefined, () => beforeBackoff());
		probeToRestore = probe;
		const db = createTestDb(path);
		opened = db;
		await ensurePiTagSnapshotReady(db, "waiter", new PiContextBudget(), "pass");
		await run(db, dir, async (onWait) => {
			beforeBackoff = onWait;
			probe.timeouts.length = 0;
			probe.busyTimeouts.length = 0;
			holder = await sqlite.withSqliteTransformPass(() =>
				startGatedSqliteWriteLocker(path),
			);
			clock = startSqliteRetryClock();
			jitter = spyOn(Math, "random").mockReturnValue(0.5);
			return {
				clock,
				timeouts: probe.timeouts,
				busyTimeouts: probe.busyTimeouts,
				release,
			};
		});
	} finally {
		jitter?.mockRestore();
		clock?.restore();
		try {
			await release();
		} finally {
			opened?.close();
			probeToRestore?.restore();
			clearContextHandlerSession("waiter");
			rmSync(dir, { recursive: true, force: true });
		}
	}
}

function install(db: ReturnType<typeof createTestDb>) {
	const fake = createFakePi();
	Object.assign(fake.pi, { getAllTools: () => [] });
	registerPiContextHandler(fake.pi as never, { db });
	const handler = fake.handlers.get("context");
	if (!handler) throw new Error("Context handler not installed");
	return handler as unknown as (
		event: { messages: ReturnType<typeof userMessage>[] },
		ctx: unknown,
	) => Promise<unknown>;
}

for (const warmSnapshot of [true, false]) {
	test(
		warmSnapshot
			? "Pi bounds a native read by the remaining turn allowance before writer admission"
			: "Pi bounds rooted snapshot preparation while a turn awaits hydration",
		async () => {
			const dir = createTestTempDirFromPath(join(tmpdir(), "pi-native-read-"));
			const path = join(dir, "context.db");
			const busyTimeouts: number[] = [];
			let restoreAdmission: (() => void) | undefined;
			let probe: ReturnType<typeof observeSqliteBusy> | undefined;
			let opened: ReturnType<typeof createTestDb> | undefined;
			try {
				const admission = spyOn(sqlite, "withAsyncPrivilegedWriter");
				restoreAdmission = () => admission.mockRestore();
				probe = observeSqliteBusy(
					(sql, method) =>
						method === "get" && sql.includes("AS foreign_revision FROM stamp"),
					undefined,
					(timeout) => busyTimeouts.push(timeout),
				);
				const db = createTestDb(path);
				opened = db;
				db.exec("PRAGMA journal_mode=DELETE; PRAGMA busy_timeout=5000");
				const handler = install(db);
				createPiTagSnapshotReader(db);
				const identity = await identities.awaitSessionIdentityDecision(
					"waiter",
					dir,
					{ db },
				);
				if (warmSnapshot) {
					await ensurePiTagSnapshotReady(
						db,
						"waiter",
						new PiContextBudget(),
						"pass",
					);
				}
				const raw = [userMessage("late native read", 1)];
				const holder = await startGatedSqliteLocker(path, "exclusive");
				const clock = startSqliteRetryClock();
				// The module line looks up the served owner before it reads tag revisions.
				// Supply the resolved owner so the exclusive lock reaches the read under test.
				const readIdentity = spyOn(
					identities,
					"awaitSessionIdentityDecision",
				).mockResolvedValue(identity);
				busyTimeouts.length = 0;
				let aborted = false;
				try {
					// The warm CTE runs through the in-pass statement router, which
					// probes at zero and retries within remaining work. Cold hydration
					// runs in a root scope and leaves the outcome reserve instead.
					const elapsed =
						PI_CONTEXT_BUDGET.workMs -
						1 -
						(warmSnapshot ? 0 : PI_CONTEXT_BUDGET.completionReserveMs);
					const result = await handler(
						{ messages: raw },
						Object.assign(fakeContext("waiter", dir, ["u"], raw), {
							getContextUsage: () => {
								if (!performance.now()) clock.elapse(elapsed);
								return undefined;
							},
							abort: () => {
								aborted = true;
							},
						}),
					);
					expect(busyTimeouts).toEqual(
						warmSnapshot
							? [0, 1]
							: [
									PI_CONTEXT_BUDGET.outcomeMs -
										PI_CONTEXT_BUDGET.completionReserveMs -
										elapsed,
								],
					);
					expect(admission).not.toHaveBeenCalled();
					expect(aborted).toBe(true);
					expect(JSON.stringify(result ?? raw)).not.toContain("§");
				} finally {
					readIdentity.mockRestore();
					clock.restore();
					holder.release();
					expect(await holder.exited).toBe(0);
				}
				const retry = await handler(
					{ messages: raw },
					fakeContext("waiter", dir, ["u"], raw),
				);
				expect(JSON.stringify(retry)).toContain("§");
			} finally {
				opened?.close();
				probe?.restore();
				restoreAdmission?.();
				clearContextHandlerSession("waiter");
				rmSync(dir, { recursive: true, force: true });
			}
		},
	);
}

test("a usable Pi LKG is replayed before any backed-off writer wait", async () => {
	await withWriterFixture(async (db, dir, start) => {
		const handler = install(db);
		const raw = [userMessage("saved prefix", 1)];
		const ctx = Object.assign(fakeContext("waiter", dir, ["u"], raw), {
			model: {
				provider: "openai-codex",
				id: "gpt-5.6-sol",
				contextWindow: 272000,
				maxTokens: 68000,
			},
			getSystemPrompt: () => "current system",
		});
		const first = await handler({ messages: structuredClone(raw) }, ctx);
		await flush();
		let backoffs = 0;
		const lock = await start(() => {
			backoffs++;
			throw new Error("LKG replay entered a backed-off writer wait");
		});
		const attempt = handler({ messages: structuredClone(raw) }, ctx);
		const replay = await attempt.catch((error: unknown) => error);
		expect(lock.busyTimeouts).toEqual([25]);
		expect(backoffs).toBe(0);
		expect(replay).toEqual(first);
		await lock.release();
		expect(await handler({ messages: structuredClone(raw) }, ctx)).toEqual(
			first,
		);
	});
});

test("Pi session metadata is read inside the acquired transaction, not after an empty preflight", async () => {
	const db = createTestDb();
	const prepare = db.prepare.bind(db);
	let firstReadHeld: boolean | undefined;
	const spy = spyOn(db, "prepare").mockImplementation((sql) => {
		const statement = prepare(sql);
		// Tag-version readiness stamps are not the session state consumed by a
		// transform. Observe execution of the full metadata projection, not when
		// a statement was merely prepared before writer admission.
		if (
			!sql.includes("FROM session_meta") ||
			!sql.includes("last_response_time")
		)
			return statement;
		return new Proxy(statement, {
			get(target, key) {
				const value = Reflect.get(target, key);
				if (key === "get")
					return (...args: unknown[]) => {
						firstReadHeld ??= db.inTransaction;
						return Reflect.apply(value, target, args);
					};
				return typeof value === "function" ? value.bind(target) : value;
			},
		});
	});
	try {
		const raw = [userMessage("unsent request", 1)];
		const handler = install(db);
		const ctx = fakeContext("waiter", process.cwd(), ["u"], raw);
		const first = await handler({ messages: structuredClone(raw) }, ctx);
		expect(firstReadHeld).toBe(true);
		// Repeat the same raw history without sending the first output or emitting
		// message_end: stored tags must replay even when the request was abandoned.
		const next = await handler({ messages: structuredClone(raw) }, ctx);
		expect(next).toEqual(first);
	} finally {
		spy.mockRestore();
		db.close();
		clearContextHandlerSession("waiter");
	}
});

test("Pi writer wait yields and performs the actual managed write after release", async () => {
	await withWriterFixture(async (db, dir, start) => {
		const handler = install(db);
		const raw = [userMessage("new turn", 1)];
		const entered = Promise.withResolvers<void>();
		const lock = await start(() => entered.resolve());
		let settled = false;
		const pending = handler(
			{ messages: raw },
			fakeContext("waiter", dir, ["u"], raw),
		).finally(() => {
			settled = true;
		});
		void pending.catch(() => {});
		await Promise.race([entered.promise, pending]);
		await flush();
		await lock.clock.advance(499);
		expect(settled).toBe(false);
		expect(lock.busyTimeouts).toEqual([25]);
		const meta = db.prepare(
			"SELECT session_id FROM session_meta WHERE session_id='waiter'",
		);
		expect(meta.get()).toBeNull();
		await lock.release();
		await lock.clock.advance(1);
		expect(lock.timeouts).toEqual([25, 25]);
		expect(JSON.stringify(await pending)).toContain("§");
		expect(meta.get()).toEqual({ session_id: "waiter" });
	});
});

test("Pi writer wait honours a supplied host abort signal before writes", async () => {
	await withWriterFixture(async (db, dir, start) => {
		const handler = install(db);
		const controller = new AbortController();
		const raw = [userMessage("cancelled", 1)];
		const ctx = Object.assign(fakeContext("waiter", dir, ["u"], raw), {
			signal: controller.signal,
		});
		const entered = Promise.withResolvers<void>();
		const lock = await start(() => entered.resolve());
		let settled = false;
		const pending = handler({ messages: raw }, ctx).finally(() => {
			settled = true;
		});
		void pending.catch(() => {});
		await Promise.race([entered.promise, pending]);
		await flush();
		expect(lock.busyTimeouts).toEqual([25]);
		expect(settled).toBe(false);
		controller.abort(new Error("host cancelled"));
		await flush();
		expect(settled).toBe(true);
		expect(await pending).toBeUndefined();
		expect(sessionMetaFixtureRow(db, "waiter")).toBeNull();
		await lock.release();
		expect(
			JSON.stringify(
				await handler(
					{ messages: raw },
					fakeContext("waiter", dir, ["u"], raw),
				),
			),
		).toContain("§");
	});
});

test("a superseded Pi waiter never writes or aborts the newer pass", async () => {
	await withWriterFixture(async (db, dir, start) => {
		const handler = install(db);
		const older = [userMessage("abandoned old input", 1)];
		let oldAborts = 0;
		const oldCtx = Object.assign(fakeContext("waiter", dir, ["old"], older), {
			abort: () => {
				oldAborts++;
			},
		});
		const oldEntered = Promise.withResolvers<void>();
		const newEntered = Promise.withResolvers<void>();
		let attempts = 0;
		const lock = await start(() => {
			(attempts++ === 0 ? oldEntered : newEntered).resolve();
		});
		let oldOutcome = "waiting for retry";
		const old = handler({ messages: older }, oldCtx)
			.then(
				() => "unexpected success",
				(error: Error) => error.message,
			)
			.then((outcome) => {
				oldOutcome = outcome;
			});
		await Promise.race([oldEntered.promise, old]);
		await flush();
		const newer = [userMessage("replacement input", 2)];
		const current = handler(
			{ messages: newer },
			fakeContext("waiter", dir, ["new"], newer),
		);
		void current.catch(() => {});
		await Promise.race([newEntered.promise, current]);
		await flush();
		expect(lock.busyTimeouts).toEqual([25, 25]);
		await lock.clock.advance(500);
		await flush();
		expect(oldOutcome).toContain("superseded");
		expect(lock.busyTimeouts).toEqual([25, 25, 25]);
		expect(
			db.prepare("SELECT * FROM tags WHERE session_id='waiter'").all(),
		).toEqual([]);
		await lock.release();
		await lock.clock.advance(1000);
		const result = await current;
		expect(oldAborts).toBe(0);
		expect(JSON.stringify(result)).toContain("replacement input");
		expect(JSON.stringify(result)).not.toContain("abandoned old input");
		expect(
			db
				.prepare("SELECT message_id FROM tags WHERE session_id='waiter'")
				.all()
				.every(
					(row) =>
						!(row as { message_id: string }).message_id.startsWith("old"),
				),
		).toBe(true);
	});
});
