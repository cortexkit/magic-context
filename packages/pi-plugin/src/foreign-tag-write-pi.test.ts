import { afterEach, expect, it, spyOn } from "bun:test";
import { rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { initializeDatabase } from "@magic-context/core/features/magic-context/storage-db";
import {
	getDroppedTagsByNumbers,
	getTagsByNumbers,
	getTagsBySession,
	insertTag,
	updateTagStatus,
} from "@magic-context/core/features/magic-context/storage-tags";
import { createTagger } from "@magic-context/core/features/magic-context/tagger";
import { resetLkgSlotsForTest } from "@magic-context/core/hooks/magic-context/lkg-slot";
import * as logger from "@magic-context/core/shared/logger";
import * as sqlite from "@magic-context/core/shared/sqlite";
import { startSqliteRetryClock } from "../../plugin/src/shared/sqlite-busy-test-support";
import { createTestTempDirFromPath } from "../../plugin/src/shared/test-temp-dir";
import {
	__test,
	clearContextHandlerSession,
	registerPiContextHandler,
} from "./context-handler";
import { setPiTransformTimingObserver } from "./context-perf-hooks";
import { PiContextBudget } from "./pi-context-budget";
import { readPiCommittedServedNumbers } from "./pi-served-identities";
import * as snapshots from "./tag-snapshot-pi";
import { startPiTagSnapshotWorker } from "./tag-snapshot-worker-client-pi";
import {
	assistantMessage,
	createFakePi,
	createTestDb,
	fakeContext,
	type PiMessage,
	textOf,
	userMessage,
} from "./test-utils.test";

const cleanups: (() => Promise<void> | void)[] = [];
afterEach(async () => {
	setPiTransformTimingObserver(undefined);
	for (const cleanup of cleanups.splice(0).reverse()) await cleanup();
	resetLkgSlotsForTest();
});

const FIRST = [
	userMessage("First question.", 1),
	assistantMessage("First answer.", 2),
];
const NEXT = [...FIRST, userMessage("Second question.", 3)];

type Handler = (
	event: { messages: PiMessage[] },
	ctx: unknown,
) => Promise<{ messages: PiMessage[] } | undefined>;

/** One real handler and a second connection to its store, as another process has. */
function harness(
	options: {
		beforeAck?: () => Promise<void>;
		heuristics?: Record<string, unknown>;
	} = {},
) {
	const root = createTestTempDirFromPath(join(tmpdir(), "pi-foreign-tag-"));
	const path = join(root, "context.db");
	const db = createTestDb(path);
	const foreign = new sqlite.Database(path);
	initializeDatabase(foreign);
	const sessionId = "foreign-tag-write";
	const jobs: ReturnType<typeof startPiTagSnapshotWorker>[] = [];
	snapshots.__setPiTagSnapshotWorkerForTests(
		db,
		(request, cached, cachedFallback) => {
			const job = startPiTagSnapshotWorker(request, {
				cached,
				cachedFallback,
				beforeAck: options.beforeAck,
			});
			jobs.push(job);
			return job;
		},
	);
	const fake = createFakePi();
	Object.assign(fake.pi, { getAllTools: () => [] });
	registerPiContextHandler(fake.pi as never, {
		db,
		protectedTags: 0,
		heuristics: options.heuristics as never,
	});
	const handler = fake.handlers.get("context") as unknown as Handler;
	const call = (messages: PiMessage[], extra: Record<string, unknown> = {}) => {
		const raw = structuredClone(messages);
		return handler(
			{ messages: raw },
			Object.assign(
				fakeContext(
					sessionId,
					root,
					raw.map((_, index) => `entry-${index + 1}`),
					raw,
				),
				{
					model: {
						provider: "openai-codex",
						id: "gpt-5.6-sol",
						contextWindow: 272_000,
						maxTokens: 68_000,
					},
					getSystemPrompt: () => "system",
				},
				extra,
			),
		);
	};
	cleanups.push(async () => {
		clearContextHandlerSession(sessionId);
		for (const job of jobs) {
			job.cancel();
			await job.released;
		}
		foreign.close();
		db.close();
		rmSync(root, { recursive: true, force: true });
	});
	return {
		db,
		foreign,
		sessionId,
		call,
		drop: (tag: number) => updateTagStatus(foreign, sessionId, tag, "dropped"),
		forgetSavedRequest: () => {
			db.prepare("DELETE FROM lkg_slots WHERE session_id = ?").run(sessionId);
			resetLkgSlotsForTest();
		},
		/** A foreign write now is refused, so no pass still holds the snapshot. */
		expectNoHold: () => {
			foreign.exec(
				"UPDATE tags SET byte_size = byte_size + 1 WHERE tag_number = 1",
			);
			expect(() => snapshots.getPiPassTagSnapshotView(db, sessionId)).toThrow(
				"tag snapshot is not ready",
			);
		},
		get loads() {
			return jobs.length;
		},
	};
}

const texts = (result: { messages: PiMessage[] } | undefined) =>
	(result?.messages ?? []).map(textOf);

/** Run `write` once, when the pipeline has finished `stage`. */
function atStage(stage: string, write: () => void) {
	let ran = false;
	setPiTransformTimingObserver((sample) => {
		if (ran || sample.stage !== stage) return;
		ran = true;
		write();
	});
	return () => ran;
}

/** Wrap the admission of the pass: `enter` runs before its first BEGIN. */
function onAdmission(hooks: {
	enter?: () => void;
	afterBeforeRetry?: (thrown: unknown) => void;
}) {
	const acquire = sqlite.withAsyncPrivilegedWriter;
	const spy = spyOn(sqlite, "withAsyncPrivilegedWriter").mockImplementation(
		(db, operation, options) => {
			hooks.enter?.();
			return acquire(db, operation, {
				...options,
				beforeRetry: async (error) => {
					let thrown: unknown;
					try {
						await options?.beforeRetry?.(error);
					} catch (replay) {
						thrown = replay;
					}
					hooks.afterBeforeRetry?.(thrown);
					if (thrown) throw thrown;
				},
			});
		},
	);
	cleanups.push(() => spy.mockRestore());
}

it("a tag dropped by the lock's holder during the admission is sent as the store has it", async () => {
	const h = harness();
	await h.call(FIRST);
	// Without a saved request the pass has to wait for the lock.
	h.forgetSavedRequest();
	let attempts = 0;
	onAdmission({
		enter: () => {
			h.foreign.exec("BEGIN IMMEDIATE");
			h.drop(1);
		},
		afterBeforeRetry: () => {
			if (++attempts === 1) h.foreign.exec("COMMIT");
		},
	});
	const loads = h.loads;
	expect(texts(await h.call(NEXT))).toEqual([
		"[dropped §1§]",
		"§2§ First answer.",
		"§3§ Second question.",
	]);
	expect(attempts).toBe(1);
	expect(h.loads).toBe(loads + 1);
});

it("a lock busy past its budget sends the saved request with the tags changed meanwhile", async () => {
	const h = harness();
	await h.call(FIRST);
	let attempts = 0;
	onAdmission({
		enter: () => {
			h.drop(1);
			h.foreign.exec("BEGIN IMMEDIATE");
		},
		afterBeforeRetry: (thrown) => {
			attempts++;
			// The loaded tags are behind the store: no early replay.
			expect(thrown).toBeUndefined();
		},
	});
	const clock = startSqliteRetryClock();
	try {
		let settled = false;
		const pass = h.call(NEXT).finally(() => {
			settled = true;
		});
		void pass.catch(() => {});
		for (let step = 0; !settled && step < 200; step++) {
			await new Promise((resolve) => setImmediate(resolve));
			// Only the writer's retries need the clock; the load is real work.
			if (attempts > 0 && h.loads === 1) await clock.advance(250);
			else await Bun.sleep(5);
		}
		const sent = texts(await pass);
		expect(sent[0]).toBe("[dropped §1§]");
		expect(sent[1]).toBe("§2§ First answer.");
		// Not tagged: the pass never got the writer.
		expect(sent[2]).toBe("Second question.");
		expect(attempts).toBeGreaterThan(1);
		expect(h.loads).toBe(2);
	} finally {
		clock.restore();
		h.foreign.exec("ROLLBACK");
	}
});

it("the early replay of a busy lock is resent as saved after the tags changed", async () => {
	const h = harness();
	const saved = await h.call(FIRST);
	let built = false;
	onAdmission({
		enter: () => h.foreign.exec("BEGIN IMMEDIATE"),
		afterBeforeRetry: (thrown) => {
			built = thrown !== undefined;
			h.drop(1);
			h.foreign.exec("COMMIT");
		},
	});
	const loads = h.loads;
	const resent = await h.call(FIRST);
	expect(built).toBe(true);
	expect(JSON.stringify(resent?.messages)).toBe(
		JSON.stringify(saved?.messages),
	);
	expect(h.loads).toBe(loads + 1);
});

for (const stage of [
	"tagSnapshotSync",
	"fallbackIdentityAndAdoption",
	"tagMessages",
	"getDroppedTagsByNumbers",
	"getTagsBySessionSnapshot",
	"postCommitStableIdMaps",
])
	it(`a foreign drop at ${stage} changes nothing in the running pass and is in the next`, async () => {
		const control = harness();
		await control.call(FIRST);
		const undisturbed = await control.call(NEXT);
		await cleanups.pop()?.();

		const h = harness();
		await h.call(FIRST);
		const loads = h.loads;
		const wrote = atStage(stage, () => h.drop(1));
		const result = await h.call(NEXT);
		expect(wrote()).toBe(true);
		expect(JSON.stringify(result?.messages)).toBe(
			JSON.stringify(undisturbed?.messages),
		);
		// Neither a worker nor a full read served the running pass.
		expect(h.loads).toBe(loads);
		expect(snapshots.isPiTagSnapshotReady(h.db, h.sessionId)).toBe(false);

		expect(texts(await h.call(NEXT))[0]).toBe("[dropped §1§]");
		expect(h.loads).toBe(loads + 1);
		expect(
			snapshots
				.getPiPassTagSnapshotView(h.db, h.sessionId)
				.map((tag) => [tag.tagNumber, tag.status]),
		).toEqual(
			getTagsBySession(h.db, h.sessionId).map((tag) => [
				tag.tagNumber,
				tag.status,
			]),
		);
	});

it("a compressed message dropped by another connection stays compressed in the running pass", async () => {
	const long = userMessage(
		"I have just really been looking at the configuration of the server, and it is basically the reason for the failure.",
		1,
	);
	const run = async (foreignDrop: boolean) => {
		const h = harness({ heuristics: { caveman: { enabled: true } } });
		await h.call([long]);
		h.db.exec("UPDATE tags SET caveman_depth = 3 WHERE tag_number = 1");
		const wrote = atStage("tagMessages", () => {
			if (foreignDrop) h.drop(1);
		});
		const result = texts(await h.call([long, ...NEXT.slice(1)]));
		expect(wrote()).toBe(true);
		await cleanups.pop()?.();
		return result;
	};
	const undisturbed = await run(false);
	expect(undisturbed[0]).toStartWith("§1§ ");
	expect(undisturbed[0]?.length).toBeLessThan(textOf(long).length);
	expect(await run(true)).toEqual(undisturbed);
});

it("a rebuild pass is sent despite a foreign drop, and the next one has it", async () => {
	const h = harness({ heuristics: {} });
	await h.call(FIRST);
	const wrote = atStage("tagMessages", () => h.drop(1));
	const pressure = {
		getContextUsage: () => ({
			tokens: 80_000,
			percent: 80,
			contextWindow: 100_000,
		}),
	};
	expect(texts(await h.call(NEXT, pressure))).toHaveLength(3);
	expect(wrote()).toBe(true);
	expect(texts(await h.call(NEXT, pressure))[0]).toBe("[dropped §1§]");
});

it("a number another connection stored for this pass's message is served and recorded", async () => {
	const h = harness();
	await h.call(FIRST);
	const wrote = atStage("tagSnapshotSync", () =>
		insertTag(h.foreign, h.sessionId, "entry-3:p0", "message", 16, 9),
	);
	expect(texts(await h.call(NEXT))[2]).toBe("§9§ Second question.");
	expect(wrote()).toBe(true);
	const { value } = h.db
		.prepare(
			"SELECT COUNT(*) AS value FROM tags WHERE session_id = ? AND message_id = 'entry-3:p0'",
		)
		.get(h.sessionId) as { value: number };
	expect(value).toBe(1);
	// The request carries number 9, so the next identity repair must know it.
	expect(readPiCommittedServedNumbers(h.db, h.sessionId)).toContain(9);
});

it("a message another connection both tagged and dropped is sent dropped", async () => {
	const h = harness();
	await h.call(FIRST);
	// With its token counts, as a running Pi stores a tag. Without them this
	// pass would fill them in, and that write of its own would load the row.
	const tokens = {
		tokenCount: 4,
		inputTokenCount: null,
		reasoningTokenCount: null,
	};
	const wrote = atStage("tagSnapshotSync", () => {
		insertTag(
			h.foreign,
			h.sessionId,
			"entry-3:p0",
			"message",
			16,
			9,
			0,
			null,
			0,
			null,
			null,
			tokens,
		);
		h.drop(9);
	});
	// Tagging takes number 9 from the store, so the pass needs that row too,
	// although the held snapshot was loaded before it existed.
	expect(texts(await h.call(NEXT))).toEqual([
		"§1§ First question.",
		"§2§ First answer.",
		"[dropped §9§]",
	]);
	expect(wrote()).toBe(true);
});

/** Fail the next pass in its pipeline, after `write`, so it resends its saved request. */
function failPipeline(write: () => void = () => {}) {
	return atStage("tagMessages", () => {
		write();
		throw new Error("injected pipeline failure");
	});
}

it("a second foreign drop right after the recovery's reload is in the resent request", async () => {
	const h = harness();
	await h.call(FIRST);
	const loads = h.loads;
	const failed = failPipeline(() => h.drop(1));
	const ensure = snapshots.ensurePiTagSnapshotReady;
	let secondDrop = false;
	const spy = spyOn(snapshots, "ensurePiTagSnapshotReady").mockImplementation(
		(...args) => {
			const loading = ensure(...args);
			if (!loading || !failed() || secondDrop) return loading;
			return loading.then(() => {
				secondDrop = true;
				h.drop(2);
			});
		},
	);
	cleanups.push(() => spy.mockRestore());
	expect(texts(await h.call(FIRST))).toEqual([
		"[dropped §1§]",
		"[dropped §2§]",
	]);
	expect(secondDrop).toBe(true);
	expect(h.loads).toBe(loads + 2);
});

it("a foreign drop after the recovery's last check does not refuse the resent request", async () => {
	const h = harness();
	const saved = await h.call(FIRST);
	const failed = failPipeline();
	const view = snapshots.getPiPassTagSnapshotView;
	let dropped = false;
	const spy = spyOn(snapshots, "getPiPassTagSnapshotView").mockImplementation(
		(...args) => {
			if (failed() && !dropped) {
				dropped = true;
				h.drop(1);
			}
			return view(...args);
		},
	);
	cleanups.push(() => spy.mockRestore());
	expect(texts(await h.call(FIRST))).toEqual(texts(saved));
	expect(dropped).toBe(true);
	// The write is not lost: the snapshot counts as behind the store, so the
	// next pass loads the tags again.
	expect(snapshots.isPiTagSnapshotReady(h.db, h.sessionId)).toBe(false);
});

it("the hold ends when the pass throws", async () => {
	const h = harness();
	const saved = await h.call(FIRST);
	const threw = atStage("tagMessages", () => {
		throw new Error("injected pipeline failure");
	});
	// The failed pass resends its saved request.
	expect(texts(await h.call(FIRST))).toEqual(texts(saved));
	expect(threw()).toBe(true);
	h.expectNoHold();
});

it("the hold ends when the pass is cancelled", async () => {
	const h = harness();
	await h.call(FIRST);
	const controller = new AbortController();
	const wrote = atStage("tagMessages", () =>
		controller.abort(new Error("host cancelled")),
	);
	expect(await h.call(NEXT, { signal: controller.signal })).toBeUndefined();
	expect(wrote()).toBe(true);
	h.expectNoHold();
});

it("a superseded pass ends its own hold and not its replacement's", async () => {
	const h = harness();
	await h.call(FIRST);
	const olderEnded = Promise.withResolvers<void>();
	let newer: ReturnType<typeof h.call> | undefined;
	let dropped = false;
	setPiTransformTimingObserver((sample) => {
		if (sample.stage !== "tagSnapshotSync") return;
		if (!newer) {
			// The replacement claims the session while the older pass is inside
			// its pipeline, and reaches its own once that one has ended.
			cleanups.push(__test.setBeforePipelineForTests(() => olderEnded.promise));
			newer = h.call([...FIRST, userMessage("Replacement question.", 4)]);
		} else if (!dropped) {
			dropped = true;
			h.drop(1);
		}
	});
	await expect(h.call(NEXT)).rejects.toThrow("superseded");
	olderEnded.resolve();
	expect(texts(await newer)).toEqual([
		"§1§ First question.",
		"§2§ First answer.",
		expect.stringContaining("Replacement question."),
	]);
	expect(dropped).toBe(true);
	h.expectNoHold();
});

it("two holds of one session are independent, and releasing twice is harmless", async () => {
	const h = harness();
	await h.call(FIRST);
	const older = snapshots.holdPiTagSnapshot(h.db, h.sessionId);
	const newer = snapshots.holdPiTagSnapshot(h.db, h.sessionId);
	h.drop(1);
	const statusOfFirst = () =>
		snapshots.getPiPassTagSnapshotView(h.db, h.sessionId)[0]?.status;
	expect(statusOfFirst()).toBe("active");
	older();
	older();
	expect(statusOfFirst()).toBe("active");
	// This connection's own write is still applied to the held rows.
	updateTagStatus(h.db, h.sessionId, 2, "dropped");
	expect(
		snapshots
			.getPiPassTagSnapshotView(h.db, h.sessionId)
			.map((tag) => tag.status),
	).toEqual(["active", "dropped"]);
	newer();
	expect(statusOfFirst).toThrow("tag snapshot is not ready");
});

it("rows read by status are replaced by the held rows of that status only", async () => {
	const h = harness();
	await h.call(FIRST);
	updateTagStatus(h.db, h.sessionId, 2, "dropped");
	cleanups.push(snapshots.holdPiTagSnapshot(h.db, h.sessionId));
	h.drop(1);
	const numbers = [1, 2];
	const dropped = getDroppedTagsByNumbers(h.db, h.sessionId, numbers);
	expect(dropped.map((tag) => tag.tagNumber)).toEqual([1, 2]);
	const asHeld = (...args: [typeof dropped, "dropped"?]) =>
		snapshots
			.piTagsAsHeld(h.db, h.sessionId, numbers, ...args)
			.map((tag) => [tag.tagNumber, tag.status]);
	expect(asHeld(dropped, "dropped")).toEqual([[2, "dropped"]]);
	expect(asHeld(getTagsByNumbers(h.db, h.sessionId, numbers))).toEqual([
		[1, "active"],
		[2, "dropped"],
	]);
});

it("an own write during a hold rereads only the numbers it changed", async () => {
	const h = harness();
	await h.call(FIRST);
	cleanups.push(snapshots.holdPiTagSnapshot(h.db, h.sessionId));
	const held = () =>
		snapshots
			.getPiPassTagSnapshotView(h.db, h.sessionId)
			.map((tag) => [tag.status, tag.byteSize]);
	const resize = (tag: number, size: number) =>
		h.db
			.prepare(
				"UPDATE tags SET byte_size = ? WHERE session_id = ? AND tag_number = ?",
			)
			.run(size, h.sessionId, tag);
	resize(1, 100);
	resize(2, 100);
	expect(held()).toEqual([
		["active", 100],
		["active", 100],
	]);
	// The first foreign write starts the held-off state; from then on each own
	// write must leave the list of changed numbers empty once it is applied.
	h.foreign.exec("UPDATE tags SET byte_size = 1 WHERE tag_number = 1");
	resize(2, 200);
	expect(held()).toEqual([
		["active", 100],
		["active", 200],
	]);
	h.drop(2);
	resize(1, 300);
	expect(held()).toEqual([
		["active", 300],
		["active", 200],
	]);
});

it("a session's snapshot stays in the full cache while a pass holds it", async () => {
	const h = harness();
	await h.call(FIRST);
	const ready = () => snapshots.isPiTagSnapshotReady(h.db, h.sessionId);
	const release = snapshots.holdPiTagSnapshot(h.db, h.sessionId);
	cleanups.push(release);
	// The cache keeps 100 sessions, and this one is its oldest.
	for (let other = 0; other < 100; other++)
		snapshots.getPiTagSnapshot(h.db, `other-${other}`);
	expect(ready()).toBe(true);
	release();
	snapshots.getPiTagSnapshot(h.db, "other-100");
	expect(ready()).toBe(false);
});

it("a foreign write between a load and its check is loaded before the wait ends", async () => {
	const h = harness();
	await h.call(FIRST);
	const loads = h.loads;
	h.drop(1);
	const budget = new PiContextBudget();
	const wait = budget.wait;
	let wrote = false;
	budget.wait = async (pending) => {
		const result = await wait(pending);
		if (!wrote) {
			wrote = true;
			h.drop(2);
		}
		return result;
	};
	await snapshots.ensurePiTagSnapshotReady(h.db, h.sessionId, budget, "pass");
	expect(wrote).toBe(true);
	expect(h.loads).toBe(loads + 2);
	expect(snapshots.isPiTagSnapshotReady(h.db, h.sessionId)).toBe(true);
	expect(
		snapshots
			.getPiPassTagSnapshotView(h.db, h.sessionId)
			.map((tag) => tag.status),
	).toEqual(["dropped", "dropped"]);
});

it("tags that cannot be loaded within the budget refuse the turn", async () => {
	let hold = false;
	const loading = Promise.withResolvers<void>();
	const credit = Promise.withResolvers<void>();
	cleanups.push(() => credit.resolve());
	const h = harness({
		beforeAck: async () => {
			if (!hold) return;
			loading.resolve();
			await credit.promise;
		},
	});
	await h.call(FIRST);
	onAdmission({
		enter: () => {
			hold = true;
			h.drop(1);
		},
	});
	const clock = startSqliteRetryClock();
	try {
		const pass = h.call(NEXT);
		void pass.catch(() => {});
		await loading.promise;
		await clock.advance(25_000);
		await expect(pass).rejects.toThrow(
			/budget exhausted|stage=pipeline elapsed=/,
		);
	} finally {
		credit.resolve();
		clock.restore();
	}
});

it("an ordinary pass with current tags starts no worker and waits for none", async () => {
	const h = harness();
	await h.call(FIRST);
	const loads = h.loads;
	const ensure = spyOn(snapshots, "ensurePiTagSnapshotReady");
	cleanups.push(() => ensure.mockRestore());
	await h.call(NEXT);
	expect(h.loads).toBe(loads);
	// The check at the start of the pass, answered without a promise. The
	// check before the pipeline finds the snapshot current and asks no more.
	expect(ensure.mock.results.map((result) => result.value)).toEqual([
		undefined,
	]);
});

it("an insert that meets an existing tag is not taken for another writer", async () => {
	const h = harness();
	await h.call(FIRST);
	expect(snapshots.isPiTagSnapshotReady(h.db, h.sessionId)).toBe(true);
	const version = () =>
		h.db
			.prepare(
				"SELECT tags_version AS n FROM session_meta WHERE session_id = ?",
			)
			.get(h.sessionId);
	const before = version();
	// Both forms a conflicting insert can take: a tag number and a tool tag's
	// identity that already exist. No production statement replaces or skips
	// the row, so the failed statement also undoes its triggers' counts.
	insertTag(h.db, h.sessionId, "call", "tool", 1, 7, 0, "read", 0, "entry-2");
	expect(() => insertTag(h.db, h.sessionId, "other", "message", 1, 7)).toThrow(
		"UNIQUE",
	);
	expect(() =>
		insertTag(h.db, h.sessionId, "call", "tool", 1, 8, 0, "read", 0, "entry-2"),
	).toThrow("UNIQUE");
	h.db.transaction(() => {
		expect(() =>
			insertTag(h.db, h.sessionId, "other", "message", 1, 7),
		).toThrow("UNIQUE");
	})();
	expect(version()).toEqual({ n: (before as { n: number }).n + 1 });
	expect(snapshots.isPiTagSnapshotReady(h.db, h.sessionId)).toBe(true);
	// The tagger's own recovery from a number it wrongly believes free.
	const tagger = createTagger();
	const number = tagger.assignTag(h.sessionId, "late", "message", 1, h.db);
	expect(number).toBeGreaterThan(7);
	expect(snapshots.isPiTagSnapshotReady(h.db, h.sessionId)).toBe(true);
});

it("a refusal logs which condition failed, with its numbers", async () => {
	const h = harness();
	await h.call(FIRST);
	const lines: string[] = [];
	const log = spyOn(logger, "sessionLog").mockImplementation(
		(_id, ...parts) => {
			// Background work of the session writes lines of its own meanwhile.
			const line = parts.join(" ");
			if (line.startsWith("tag snapshot refused")) lines.push(line);
		},
	);
	cleanups.push(() => log.mockRestore());
	h.drop(1);
	expect(() => snapshots.assertPiTagSnapshotReady(h.db, h.sessionId)).toThrow(
		"tag snapshot is not ready",
	);
	expect(lines).toHaveLength(1);
	expect(lines[0]).toMatch(
		/^tag snapshot refused: reason=foreign_revision foreignRevision=\d+:-?\d+ current=\d+:-?\d+ durableWrites=\d+ ownWrites=\d+ fallback=present projection=pass held=false$/,
	);
	await snapshots.ensurePiTagSnapshotReady(
		h.db,
		h.sessionId,
		new PiContextBudget(),
		"pass",
	);
	snapshots.assertPiTagSnapshotReady(h.db, h.sessionId);
	expect(lines).toHaveLength(1);
});
