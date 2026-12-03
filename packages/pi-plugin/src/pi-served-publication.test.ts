import { expect, spyOn, test } from "bun:test";
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import {
	readReplayEnvelope,
	updateReplayDocument,
} from "@magic-context/core/features/magic-context/storage-replay-document";
import { __test as decisionLog } from "@magic-context/core/features/magic-context/transform-decision-log";
import * as persistence from "@magic-context/core/hooks/magic-context/lkg-persist";
import {
	clearLkgFenceProcessState,
	invalidateCleanLkgRecoveryFence,
	lkgRecoveryFencePath,
	lkgRecoverySlotKey,
	__test as recoveryFence,
} from "@magic-context/core/hooks/magic-context/lkg-recovery-fence";
import { checkLkgDurability } from "@magic-context/core/hooks/magic-context/lkg-served-marker";
import {
	dropSlot,
	getInMemorySlot,
	resetLkgSlotsForTest,
} from "@magic-context/core/hooks/magic-context/lkg-slot";
import * as logger from "@magic-context/core/shared/logger";
import * as storageMutex from "@magic-context/core/shared/storage-file-mutex";
import { rejectSessionMetaCollectionWrites } from "../../plugin/src/features/magic-context/__tests__/session-meta-faults";
import { patchSessionMeta } from "../../plugin/src/features/magic-context/__tests__/session-meta-fixture";
import {
	sessionMetaCollectionSelect,
	updateSessionMetaCollection,
} from "../../plugin/src/features/magic-context/storage-session-collections";
import { createTestTempDir } from "../../plugin/src/shared/test-temp-dir";
import {
	clearContextHandlerSession,
	registerPiContextHandler,
} from "./context-handler";
import { createPiLkgCoordinator } from "./pi-lkg";
import {
	publishPiServedNumbers,
	readPiCommittedServedNumbers,
} from "./pi-served-identities";
import { readPiIdentityRebuilds } from "./pi-tag-identity-repair";
import { observePiPublicationForTest } from "./publication-observer-fixture.test";
import {
	capturePiServedArray,
	flushPiServedArrayLedger,
	getPiLastServedArray,
	getPiServedArrayLedgerPath,
	getPiServedTagNumbers,
	getPiServedTagNumbersPath,
} from "./served-array-ledger";
import {
	createFakePi,
	createTestDb,
	fakeContext,
	userMessage,
} from "./test-utils.test";

let fixtureSequence = 0;
async function fixture(
	run: (
		db: ReturnType<typeof createTestDb>,
		sessionId: string,
		root: string,
	) => void | Promise<void>,
) {
	const { dir: root, cleanup } = createTestTempDir("pi-pair-publication-");
	const dataHome = process.env.XDG_DATA_HOME;
	const configHome = process.env.XDG_CONFIG_HOME;
	process.env.XDG_DATA_HOME = root;
	process.env.XDG_CONFIG_HOME = root;
	const db = createTestDb(join(root, "context.db"));
	const sessionId = `pi-pair-publication-${fixtureSequence++}`;
	try {
		await run(db, sessionId, root);
	} finally {
		flushPiServedArrayLedger();
		clearContextHandlerSession(sessionId);
		resetLkgSlotsForTest();
		db.close();
		if (dataHome === undefined) delete process.env.XDG_DATA_HOME;
		else process.env.XDG_DATA_HOME = dataHome;
		if (configHome === undefined) delete process.env.XDG_CONFIG_HOME;
		else process.env.XDG_CONFIG_HOME = configHome;
		cleanup();
	}
}

function capture(db: ReturnType<typeof createTestDb>, sessionId: string) {
	const coordinator = createPiLkgCoordinator(db, () => {
		throw new Error("managed publication must not defer");
	});
	const raw = [userMessage("input", 1)];
	return (
		text: string,
		numbers: number[],
		publish = () => publishPiServedNumbers(db, sessionId, numbers),
	) =>
		coordinator.captureAppliedPass({
			snapshot: coordinator.beginPass({
				sessionId,
				messages: raw,
				entryIds: ["entry-1"],
				modelKey: null,
				providerKey: null,
			}),
			outputMessages: [userMessage(text, 1)],
			outputEntryIds: ["entry-1"],
			cacheBusting: false,
			publishServedNumbers: publish,
		});
}

test("LKG and served identities roll back together when metadata publication fails", async () => {
	await fixture((db, sessionId) => {
		const publish = capture(db, sessionId);
		publish("§1§ accepted", [1]);
		const before = persistence.loadPersistedLkgSlot(db, sessionId)?.jsonPrefix;
		expect(() =>
			publish("§2§ rejected", [2], () => {
				publishPiServedNumbers(db, sessionId, [2]);
				throw new Error("storage failure after identity update");
			}),
		).toThrow("Pi LKG/served publication failed");
		expect(readPiCommittedServedNumbers(db, sessionId)).toEqual([1]);
		expect(persistence.loadPersistedLkgSlot(db, sessionId)?.jsonPrefix).toBe(
			before,
		);
		expect(getInMemorySlot(sessionId)?.jsonPrefix).toBe(before);
	});
});

test("managed LKG serialization failure publishes no identities", async () => {
	await fixture((db, sessionId) => {
		const coordinator = createPiLkgCoordinator(db);
		const raw = [userMessage("input", 1)];
		expect(() =>
			coordinator.captureAppliedPass({
				snapshot: coordinator.beginPass({
					sessionId,
					messages: raw,
					entryIds: ["entry-1"],
					modelKey: null,
					providerKey: null,
				}),
				outputMessages: [
					{
						toJSON() {
							throw new Error("cannot serialize request");
						},
					},
				],
				cacheBusting: false,
				publishServedNumbers: () => publishPiServedNumbers(db, sessionId, [1]),
			}),
		).toThrow("cannot serialize request");
		expect(readPiCommittedServedNumbers(db, sessionId)).toEqual([]);
		expect(persistence.loadPersistedLkgSlot(db, sessionId)).toBeUndefined();
		expect(getInMemorySlot(sessionId)).toBeUndefined();
	});
});

test("committed identities union legacy JSONL and survive LKG invalidation without erasing replay namespaces", async () => {
	await fixture((db, sessionId) => {
		capturePiServedArray(sessionId, [userMessage("legacy", 1)], {
			servedTagNumbers: [9],
		});
		expect(
			updateReplayDocument(db, sessionId, (doc) => {
				doc.version = 2;
				doc.piNative = { sentinel: "native state" };
				doc.trailingBlank = { assistant: "strip" };
				return true;
			}),
		).toBe(true);
		capture(db, sessionId)("§1§ current", [1]);
		expect([...getPiServedTagNumbers(sessionId, undefined, db)]).toEqual([
			9, 1,
		]);
		dropSlot(sessionId, "test history removal");
		clearContextHandlerSession(sessionId);
		expect([...getPiServedTagNumbers(sessionId, undefined, db)]).toEqual([
			9, 1,
		]);
		expect(readReplayEnvelope(db, sessionId).piNative).toEqual({
			sentinel: "native state",
		});
		expect(readReplayEnvelope(db, sessionId).trailingBlank).toEqual({
			assistant: "strip",
		});
	});
});

for (const failure of ["db-save", "late-commit"] as const) {
	test(
		failure === "late-commit"
			? "real managed handler refuses late-commit without late served evidence"
			: "real managed handler serves pair-save failure without publishing evidence",
		async () => {
			await fixture(async (db, sessionId, root) => {
				const fake = createFakePi();
				registerPiContextHandler(fake.pi as never, { db });
				const handler = fake.handlers.get("context");
				if (!handler) throw new Error("context handler missing");
				const raw = [userMessage("pair before dispatch", 1)];
				const ctx = fakeContext(sessionId, root, ["entry-1"], raw);
				let now = 0;
				const clock = spyOn(performance, "now").mockImplementation(() => now);
				const save = persistence.saveLkgSlotToDb;
				const publication = observePiPublicationForTest(sessionId);
				const saver = spyOn(persistence, "saveLkgSlotToDb").mockImplementation(
					(...args) => {
						const committed = save(...args);
						if (failure === "late-commit") now = 26_000;
						return committed;
					},
				);
				if (failure === "db-save")
					db.exec(
						"CREATE TRIGGER reject_lkg BEFORE INSERT ON lkg_slots BEGIN SELECT RAISE(ABORT, 'fixture storage failure'); END",
					);
				try {
					const pending = handler({ messages: raw } as never, ctx as never);
					if (failure === "late-commit")
						await expect(pending).rejects.toThrow(
							"stage=LKG/served publication elapsed=26000ms",
						);
					else {
						const served = (await pending) as { messages: unknown[] };
						expect(JSON.stringify(served.messages)).toContain(
							"§1§ pair before dispatch",
						);
						publication.expect("commit_failed", "pair_commit_failed", 1, 1);
					}
					expect(saver).toHaveBeenCalledTimes(1);
					flushPiServedArrayLedger();
					expect(getInMemorySlot(sessionId)).toBeUndefined();
					expect(existsSync(getPiServedTagNumbersPath(sessionId))).toBe(false);
					expect(existsSync(getPiServedArrayLedgerPath(sessionId))).toBe(false);
					if (failure === "late-commit") {
						const durable = persistence.loadPersistedLkgSlot(db, sessionId);
						expect(durable?.jsonPrefix).toContain("§1§ pair before dispatch");
						expect(readPiCommittedServedNumbers(db, sessionId)).toEqual([1]);
					} else {
						expect(
							persistence.loadPersistedLkgSlot(db, sessionId),
						).toBeUndefined();
						expect(readPiCommittedServedNumbers(db, sessionId)).toEqual([]);
					}
				} finally {
					saver.mockRestore();
					publication.restore();
					clock.mockRestore();
				}
			});
		},
	);
}

test("real managed handler certifies the request it returns, and a late commit stays uncertified", async () => {
	for (const late of [false, true]) {
		await fixture(async (db, sessionId, root) => {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, { db });
			const handler = fake.handlers.get("context");
			if (!handler) throw new Error("context handler missing");
			const raw = [userMessage("certified at dispatch", 1)];
			const ctx = fakeContext(sessionId, root, ["entry-1"], raw);
			let now = 0;
			const clock = spyOn(performance, "now").mockImplementation(() => now);
			const save = persistence.saveLkgSlotToDb;
			const saver = spyOn(persistence, "saveLkgSlotToDb").mockImplementation(
				(...args) => {
					const committed = save(...args);
					if (late) now = 26_000;
					return committed;
				},
			);
			try {
				const pending = handler({ messages: raw } as never, ctx as never);
				if (late) await expect(pending).rejects.toThrow("elapsed=26000ms");
				else await pending;
				expect(
					persistence.loadPersistedLkgSlot(db, sessionId)?.jsonPrefix,
				).toContain("certified at dispatch");
				const status = checkLkgDurability(db, sessionId);
				if (late) {
					expect(status).toEqual({
						durable: true,
						servedCaptureId: null,
						certified: false,
					});
					expect(
						persistence.createDbLkgPersistence(db).load(sessionId),
					).toBeUndefined();
				} else {
					expect(status.durable && status.servedCaptureId).toBe(1);
				}
			} finally {
				saver.mockRestore();
				clock.mockRestore();
			}
		});
	}
});

test("a request the dispatch wrapper refuses after the handler returns stays uncertified and unhydrated", async () => {
	await fixture(async (db, sessionId, root) => {
		const fake = createFakePi();
		let now = 0;
		const clock = spyOn(performance, "now").mockImplementation(() => now);
		// The handler's last hook runs after its own deadline checks: crossing the
		// deadline here lets the handler return, and the wrapper then refuses.
		registerPiContextHandler(fake.pi as never, {
			db,
			onPostprocess: () => {
				now = 26_000;
			},
		});
		const handler = fake.handlers.get("context");
		if (!handler) throw new Error("context handler missing");
		const raw = [userMessage("refused after return", 1)];
		const ctx = fakeContext(sessionId, root, ["entry-1"], raw);
		try {
			await expect(
				handler({ messages: raw } as never, ctx as never),
			).rejects.toThrow("elapsed=26000ms");
			expect(
				persistence.loadPersistedLkgSlot(db, sessionId)?.jsonPrefix,
			).toContain("refused after return");
			expect(checkLkgDurability(db, sessionId)).toEqual({
				durable: true,
				servedCaptureId: null,
				certified: false,
			});
			expect(
				persistence.createDbLkgPersistence(db).load(sessionId),
			).toBeUndefined();
		} finally {
			clock.mockRestore();
		}
	});
});

async function latePublication(
	db: ReturnType<typeof createTestDb>,
	sessionId: string,
	root: string,
	fence:
		| "clean"
		| "dirty at entry"
		| "dirty at commit"
		| "dirty read start"
		| "contended at cleanup",
) {
	const fake = createFakePi();
	Object.assign(fake.pi, { appendEntry: () => {} });
	registerPiContextHandler(fake.pi as never, { db });
	const handler = fake.handlers.get("context");
	if (!handler) throw new Error("context handler missing");
	const notices: string[] = [];
	let aborts = 0;
	const pass = async (count: number) => {
		const raw = Array.from({ length: count }, (_, i) =>
			userMessage(`publication input ${i + 1}`, i + 1),
		);
		const ctx = {
			...fakeContext(
				sessionId,
				root,
				raw.map((_, i) => `entry-${i + 1}`),
				raw,
			),
			abort: () => {
				aborts++;
			},
			ui: {
				notify: (message: string, level: string) => {
					if (level === "error") notices.push(message);
				},
			},
		};
		return (await handler({ messages: raw } as never, ctx as never)) as {
			messages: unknown[];
		};
	};
	await pass(1);
	const servedBefore = getPiLastServedArray(sessionId);
	const prior = persistence.loadPersistedLkgSlot(db, sessionId);
	if (!prior) throw new Error("first publication must have committed");
	const path = lkgRecoveryFencePath(sessionId);
	const readFence = () =>
		existsSync(path) ? JSON.parse(readFileSync(path, "utf8")) : undefined;
	if (fence === "dirty at entry")
		invalidateCleanLkgRecoveryFence(sessionId, () => prior);
	const before = readFence();
	expect(before?.state).toBe(fence === "dirty at entry" ? "dirty" : undefined);
	const originalSave = persistence.saveLkgSlotToDb;
	const save = spyOn(persistence, "saveLkgSlotToDb").mockImplementation(
		(...args) => {
			// A rebuild may remove the old fence before publication. Seed it here to
			// exercise the saver that must verify its commit under the dirty fence.
			if (fence === "dirty at commit" || fence === "dirty read start") {
				invalidateCleanLkgRecoveryFence(sessionId, () => prior);
				args[4] = { ...args[4], rebuild: true };
			}
			return originalSave(...args);
		},
	);
	let now = 0;
	let mutexClockReads = 0;
	let commits = 0;
	let atCommit: ReturnType<typeof readFence>;
	const resetObserver = recoveryFence.setObserver((phase) => {
		if (phase === "committed") {
			expect(db.inTransaction).toBe(false);
			atCommit = readFence();
			commits++;
			if (fence !== "dirty read start") now = 38_002;
		}
	});
	const clock = spyOn(performance, "now").mockImplementation(() => {
		if (mutexClockReads > 0 && --mutexClockReads === 0) now += 1_000;
		return now;
	});
	let readAttempts = 0;
	const originalExec = db.exec.bind(db);
	const exec = spyOn(db, "exec").mockImplementation((sql) => {
		if (commits && sql === "BEGIN DEFERRED") {
			readAttempts++;
			if (fence === "dirty read start") now = 38_002;
		}
		return originalExec(sql);
	});
	let selectedSlots = 0;
	const originalPrepare = db.prepare.bind(db);
	const prepare = spyOn(db, "prepare").mockImplementation((sql) => {
		if (commits && sql.startsWith("SELECT * FROM lkg_slots")) selectedSlots++;
		return originalPrepare(sql);
	});
	const sessionLog = spyOn(logger, "sessionLog");
	const lock = storageMutex.withStorageFileMutex;
	let refusedMutexes = 0;
	const mutex = spyOn(storageMutex, "withStorageFileMutex").mockImplementation(
		(directory, work, timeout) => {
			if (
				fence === "contended at cleanup" &&
				commits &&
				directory === `${path}.locks`
			) {
				refusedMutexes++;
				expect(timeout).toBeUndefined();
				return lock(directory, () => {
					// Let the inner lock set its deadline and then expire it when
					// the inner lock sees the live ticket. No real wait is needed.
					mutexClockReads = 2;
					return lock(directory, work, timeout);
				});
			}
			return lock(directory, work, timeout);
		},
	);
	let diagnostics: string[] = [];
	try {
		await pass(2);
		expect(selectedSlots).toBe(0);
		diagnostics = sessionLog.mock.calls
			.filter(([id]) => id === sessionId)
			.map(
				([, prefix, data]) =>
					`${prefix}${data instanceof Error ? ` ${data.message}` : ""}`,
			);
	} finally {
		resetObserver();
		save.mockRestore();
		clock.mockRestore();
		exec.mockRestore();
		prepare.mockRestore();
		sessionLog.mockRestore();
		mutex.mockRestore();
	}
	expect(commits).toBe(1);
	expect(aborts).toBe(1);
	expect(notices).toHaveLength(1);
	expect(getInMemorySlot(sessionId)?.jsonPrefix ?? "").not.toContain("§2§");
	expect(getPiLastServedArray(sessionId)).toBe(servedBefore);
	expect(readPiCommittedServedNumbers(db, sessionId)).toEqual([1, 2]);
	const committed = persistence.loadPersistedLkgSlot(db, sessionId);
	if (!committed) throw new Error("late publication must have committed");
	expect(committed.jsonPrefix).toContain("§2§ publication input 2");
	const after = readFence();
	const inMemoryAfter = getInMemorySlot(sessionId);
	clearContextHandlerSession(sessionId);
	resetLkgSlotsForTest();
	clearLkgFenceProcessState(sessionId);
	if (fence === "contended at cleanup") {
		expect(refusedMutexes).toBe(1);
		expect(notices[0]).toContain("elapsed=39002ms");
		expect(after).toBeUndefined();
		expect(inMemoryAfter?.jsonPrefix).toBe(prior.jsonPrefix);
		const reopened = createTestDb(join(root, "context.db"));
		try {
			const coordinator = createPiLkgCoordinator(reopened);
			const snapshot = coordinator.beginPass({
				sessionId,
				messages: [
					userMessage("publication input 1", 1),
					userMessage("publication input 2", 2),
				],
				entryIds: ["entry-1", "entry-2"],
				modelKey: committed.modelKey,
				providerKey: committed.providerKey,
			});
			expect(coordinator.recoveryFor(snapshot)).toEqual({});
			const fallback = coordinator.replay(snapshot);
			// A request saved but never handed to the provider is not the last
			// good request after restart. The next pass rebuilds instead.
			expect(fallback.ok).toBe(false);
		} finally {
			reopened.close();
			resetLkgSlotsForTest();
			createPiLkgCoordinator(db);
		}
		// Compare replay to a healthy repair from the same DB state, differing
		// only by the recorded recovery obligation that the lock miss lost.
		invalidateCleanLkgRecoveryFence(sessionId, () => committed);
	}
	const next = await pass(2);
	const nextReason =
		decisionLog.getPendingPi(sessionId)?.lkgFrozenReleaseReason;
	expect(aborts).toBe(1);
	expect(JSON.stringify(next.messages)).toBe(committed.jsonPrefix);
	expect(readPiCommittedServedNumbers(db, sessionId)).toEqual([1, 2]);
	expect(getPiLastServedArray(sessionId)).toBe(committed.jsonPrefix);
	return {
		atCommit,
		after,
		nextReason,
		prior,
		committed,
		notice: notices[0],
		diagnostics,
		readAttempts,
	};
}

test("late publication with a contended clean fence does not replay unsent bytes after restart", async () => {
	await fixture(async (db, sessionId, root) => {
		const { nextReason } = await latePublication(
			db,
			sessionId,
			root,
			"contended at cleanup",
		);
		expect(nextReason).toBe("lkg_restart_rebuild");
	});
});

for (const fence of ["clean", "dirty at commit"] as const) {
	test(`late publication refusal reports the saved request (${fence} fence)`, async () => {
		await fixture(async (db, sessionId, root) => {
			const { notice, diagnostics, readAttempts } = await latePublication(
				db,
				sessionId,
				root,
				fence,
			);
			const detail =
				"stage=LKG/served publication elapsed=38002ms recovery=request saved; too late to hand over";
			expect(notice).toBe(
				`Magic Context could not safely prepare this turn; send your message again. ${detail}`,
			);
			expect(diagnostics).toContain(
				"LKG/served publication: request saved; too late to hand over; elapsed=38002ms",
			);
			expect(
				diagnostics.filter((line) =>
					line.startsWith("LKG snapshot durable load"),
				),
			).toEqual([]);
			expect(readAttempts).toBe(0);
		});
	});
}

for (const fence of ["clean", "dirty at entry"] as const) {
	test(`late publication dirties the clean fence at the committed generation (${fence})`, async () => {
		await fixture(async (db, sessionId, root) => {
			const { atCommit, after, nextReason, committed, readAttempts } =
				await latePublication(db, sessionId, root, fence);
			expect(atCommit).toBeUndefined();
			expect(nextReason).toBe("lkg_restart_rebuild");
			expect(after).toMatchObject({
				state: "dirty",
				slotKey: lkgRecoverySlotKey(committed),
			});
			expect(readAttempts).toBe(0);
		});
	});
}

test("late publication does not certify an existing dirty fence without readback", async () => {
	await fixture(async (db, sessionId, root) => {
		const { atCommit, after, nextReason, prior, readAttempts } =
			await latePublication(db, sessionId, root, "dirty at commit");
		expect(atCommit).toMatchObject({
			state: "dirty",
			slotKey: lkgRecoverySlotKey(prior),
		});
		expect(after).toEqual(atCommit);
		expect(nextReason).toBe("lkg_restart_rebuild");
		expect(readAttempts).toBe(0);
	});
});

test("late publication labels a read rejected by the SQLite outcome guard", async () => {
	await fixture(async (db, sessionId, root) => {
		const { diagnostics, readAttempts } = await latePublication(
			db,
			sessionId,
			root,
			"dirty read start",
		);
		expect(readAttempts).toBe(1);
		expect(
			diagnostics.filter((line) =>
				line.startsWith("LKG snapshot durable load"),
			),
		).toEqual([
			"LKG snapshot durable load denied by outcome clock: stage=LKG/served publication elapsed=38002ms recovery=not attempted",
		]);
	});
});

for (const limitation of [
	"branch-unavailable",
	"identical-unsaved-twins",
] as const) {
	test(`serves recurring ${limitation} captures and records admitted numbers only`, async () => {
		await fixture(async (db, sessionId, root) => {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, { db });
			const handler = fake.handlers.get("context");
			if (!handler) throw new Error("context handler missing");
			const hello = userMessage("known entry", 2);
			const raw =
				limitation === "branch-unavailable"
					? [userMessage("unmapped entry", 1)]
					: [
							userMessage("unsaved twin", 1),
							userMessage("unsaved twin", 1),
							hello,
						];
			const ctx = fakeContext(sessionId, root, ["known"], [hello]);
			if (limitation === "branch-unavailable")
				ctx.sessionManager.getBranch = () => {
					throw new Error("branch unavailable");
				};
			const publication = observePiPublicationForTest(sessionId);
			try {
				const wires: string[] = [];
				for (let pass = 0; pass < 3; pass++) {
					const served = (await handler(
						{ messages: structuredClone(raw) } as never,
						ctx as never,
					)) as { messages: unknown[] };
					wires.push(JSON.stringify(served.messages));
				}
				expect(wires.every((wire) => wire === wires[0])).toBe(true);
				expect(wires[0]).toContain("§1§");
				const expectedNumbers =
					limitation === "branch-unavailable" ? [1] : [1, 2, 3];
				expect(readPiCommittedServedNumbers(db, sessionId)).toEqual(
					expectedNumbers,
				);
				expect([...getPiServedTagNumbers(sessionId)]).toEqual(expectedNumbers);
				expect(persistence.loadPersistedLkgSlot(db, sessionId)).toBeUndefined();
				expect(getInMemorySlot(sessionId)).toBeUndefined();
				publication.expect(
					"numbers_only",
					limitation === "branch-unavailable"
						? "lkg_entry_ids_unavailable"
						: "lkg_duplicate_entry_id",
					3,
				);
			} finally {
				publication.restore();
			}
		});
	});
}

test("number-only write failure serves without publishing and counts every failed pass", async () => {
	await fixture(async (db, sessionId, root) => {
		const fake = createFakePi();
		registerPiContextHandler(fake.pi as never, { db });
		const handler = fake.handlers.get("context");
		if (!handler) throw new Error("context handler missing");
		const raw = [userMessage("servable without evidence", 1)];
		const ctx = fakeContext(sessionId, root);
		ctx.sessionManager.getBranch = () => {
			throw new Error("branch unavailable");
		};
		rejectSessionMetaCollectionWrites(
			db,
			"trailing_blank_decisions",
			"reject_number_evidence",
			{
				error: "fixture evidence IO failure",
				when: (value) =>
					typeof value === "string" && value.includes('"piServedTagNumbers"'),
			},
		);
		const publication = observePiPublicationForTest(sessionId);
		try {
			for (let pass = 0; pass < 3; pass++) {
				const served = (await handler(
					{ messages: structuredClone(raw) } as never,
					ctx as never,
				)) as { messages: unknown[] };
				expect(JSON.stringify(served.messages)).toContain(
					"§1§ servable without evidence",
				);
			}
			expect(readPiCommittedServedNumbers(db, sessionId)).toEqual([]);
			expect(persistence.loadPersistedLkgSlot(db, sessionId)).toBeUndefined();
			expect(getInMemorySlot(sessionId)).toBeUndefined();
			expect(existsSync(getPiServedTagNumbersPath(sessionId))).toBe(false);
			publication.expect("commit_failed", "number_write_failed", 3);
		} finally {
			publication.restore();
		}
	});
});

for (const envelope of [
	"{",
	JSON.stringify({ version: 3, trailingBlank: {}, future: "preserve" }),
	JSON.stringify({
		version: 2,
		trailingBlank: {},
		piServedTagNumbers: "invalid",
	}),
]) {
	test(`unreadable publication envelope serves without writing: ${envelope}`, async () => {
		await fixture(async (db, sessionId, root) => {
			expect(updateReplayDocument(db, sessionId, () => false)).toBe(true);
			updateSessionMetaCollection(
				db,
				sessionId,
				"trailing_blank_decisions",
				envelope,
			);
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, { db });
			const handler = fake.handlers.get("context");
			if (!handler) throw new Error("context handler missing");
			const raw = [userMessage("serve but preserve envelope", 1)];
			const ctx = fakeContext(sessionId, root, ["entry"], raw);
			const publication = observePiPublicationForTest(sessionId);
			try {
				for (let pass = 0; pass < 3; pass++) {
					const served = (await handler(
						{ messages: structuredClone(raw) } as never,
						ctx as never,
					)) as { messages: unknown[] };
					expect(JSON.stringify(served.messages)).toContain(
						"§1§ serve but preserve envelope",
					);
				}
				expect(
					db
						.prepare(
							`SELECT ${sessionMetaCollectionSelect("trailing_blank_decisions", "trailing_blank_decisions", db)} FROM session_meta WHERE session_id = ?`,
						)
						.get(sessionId),
				).toEqual({ trailing_blank_decisions: envelope });
				expect(
					db
						.prepare("SELECT session_id FROM lkg_slots WHERE session_id = ?")
						.get(sessionId) ?? undefined,
				).toBeUndefined();
				expect(getInMemorySlot(sessionId)).toBeUndefined();
				expect([...getPiServedTagNumbers(sessionId, undefined, db)]).toEqual(
					[],
				);
				expect(existsSync(getPiServedTagNumbersPath(sessionId))).toBe(false);
				publication.expect("skipped", "envelope_unreadable", 3);
			} finally {
				publication.restore();
			}
		});
	});
}

test("unpaired envelope-conflict repairs once and keeps serving", async () => {
	await fixture(async (db, sessionId, root) => {
		expect(updateReplayDocument(db, sessionId, () => false)).toBe(true);
		patchSessionMeta(db, sessionId, { trailing_blank_decisions: "{" });
		const fake = createFakePi();
		registerPiContextHandler(fake.pi as never, { db });
		const handler = fake.handlers.get("context");
		if (!handler) throw new Error("context handler missing");
		const raw = [userMessage("unpaired identity", 1)];
		const unknown = fakeContext(sessionId, root);
		unknown.sessionManager.getBranch = () => {
			throw new Error("branch unavailable");
		};
		const publication = observePiPublicationForTest(sessionId);
		try {
			const first = (await handler(
				{ messages: structuredClone(raw) } as never,
				unknown as never,
			)) as { messages: unknown[] };
			expect(JSON.stringify(first.messages)).toContain("§1§ unpaired identity");
			db.prepare(
				"INSERT INTO tags(message_id,type,status,session_id,tag_number,byte_size) VALUES ('real:p0','message','active',?,9,0)",
			).run(sessionId);
			db.prepare(
				"INSERT INTO source_contents(tag_id,session_id,content,created_at,harness) VALUES (9,?,'unpaired identity',0,'pi')",
			).run(sessionId);
			const real = fakeContext(sessionId, root, ["real"], raw);
			const repairs: unknown[] = [];
			const wires: string[] = [];
			for (let pass = 0; pass < 3; pass++) {
				const served = (await handler(
					{ messages: structuredClone(raw) } as never,
					real as never,
				)) as { messages: unknown[] };
				wires.push(JSON.stringify(served.messages));
				repairs.push(readPiIdentityRebuilds(db, sessionId));
			}
			expect(wires.every((wire) => wire === wires[0])).toBe(true);
			expect(wires[0]).toContain("§9§ unpaired identity");
			expect(repairs[0]).toHaveLength(1);
			expect(repairs[1]).toEqual(repairs[0]);
			expect(repairs[2]).toEqual(repairs[0]);
			expect(
				db
					.prepare("SELECT session_id FROM lkg_slots WHERE session_id = ?")
					.get(sessionId) ?? undefined,
			).toBeUndefined();
			expect(existsSync(getPiServedTagNumbersPath(sessionId))).toBe(false);
			publication.expect("skipped", "envelope_unreadable", 4);
		} finally {
			publication.restore();
		}
	});
});
