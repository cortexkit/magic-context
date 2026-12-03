import { expect, test } from "bun:test";
import { constants, copyFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
	type ContextDatabase,
	getPendingOps,
	getTagsBySession,
	queuePendingOp,
} from "@magic-context/core/features/magic-context/storage";
import { getNativeReplayState } from "@magic-context/core/features/magic-context/storage-native-replay";
import { createTagger } from "@magic-context/core/features/magic-context/tagger";
import {
	applyFlushedStatuses,
	applyPendingOperations,
} from "@magic-context/core/hooks/magic-context/apply-operations";
import { scaleTest } from "@magic-context/core/shared/slow-test";
import { tagTranscript } from "@magic-context/core/shared/tag-transcript";
import { createTestTempDirFromPath } from "@magic-context/core/shared/test-temp-dir";
import {
	type DropHost,
	history,
	project,
	seedHistory,
	session,
} from "../scripts/experiments/perf/queued-drops-fixture";
import {
	authorizePiToolRemoval,
	probePiToolRemoval,
	withPiToolRemovalBatch,
} from "./native-replay-state-pi";
import { createTestDb } from "./test-utils.test";
import { createPiTranscript } from "./transcript-pi";

type SqlWork = Map<string, { calls: number; rows: number; args: unknown[] }>;

function trackSqlWork(db: ContextDatabase) {
	const work: SqlWork = new Map();
	let recording = false;
	function record(sql: string, args: unknown[] = []) {
		if (!recording) return;
		let entry = work.get(sql);
		if (!entry) {
			entry = { calls: 0, rows: 0, args };
			work.set(sql, entry);
		}
		entry.calls++;
		return entry;
	}

	const exec = db.exec.bind(db);
	db.exec = ((sql: string) => {
		record(sql);
		return exec(sql);
	}) as typeof db.exec;
	const prepare = db.prepare.bind(db);
	db.prepare = ((sql: string) => {
		const statement = prepare(sql);
		for (const method of ["run", "get", "all"] as const) {
			const execute = statement[method].bind(statement);
			Object.defineProperty(statement, method, {
				value: (...args: unknown[]) => {
					const entry = record(sql, args);
					const result = execute(...args);
					if (entry && method === "all")
						entry.rows += (result as unknown[]).length;
					if (
						entry &&
						method === "get" &&
						result !== null &&
						result !== undefined
					)
						entry.rows++;
					return result;
				},
			});
		}
		const iterate = statement.iterate.bind(statement);
		Object.defineProperty(statement, "iterate", {
			value: (...args: unknown[]) => {
				const entry = record(sql, args);
				const iterator = iterate(...args);
				if (entry) {
					const next = iterator.next.bind(iterator);
					iterator.next = () => {
						const result = next();
						if (!result.done) entry.rows++;
						return result;
					};
				}
				return iterator;
			},
		});
		return statement;
	}) as typeof db.prepare;

	return (drain: () => void): SqlWork => {
		recording = true;
		try {
			drain();
			return work;
		} finally {
			recording = false;
		}
	};
}

function projectBatchedPi(raw: unknown[], db: ContextDatabase) {
	const saved = new Map(getNativeReplayState(db, session).toolInputs);
	const removal = { db, sessionId: session, saved, canApply: true };
	const transcript = createPiTranscript(raw, session, undefined, {
		authorizeToolRemoval: (callId) =>
			authorizePiToolRemoval({ ...removal, callId }),
		probeToolRemoval: (callId) => probePiToolRemoval({ ...removal, callId }),
	});
	const tagger = createTagger();
	tagger.initFromDb(session, db);
	const { targets } = tagTranscript(session, transcript, tagger, db);
	return {
		apply: () =>
			db
				.transaction(() =>
					withPiToolRemovalBatch(removal, (flush) => {
						const applied = applyPendingOperations(
							session,
							db,
							targets,
							new Set(),
						);
						flush();
						return applied;
					}),
				)
				.immediate(),
		commit: () => transcript.commit(),
	};
}

type DropFixture =
	| { kind: "cold"; snapshotPath: string }
	| {
			kind: "counted";
			count: 192 | 768;
			snapshotPath: string;
			verify?: (db: ContextDatabase, work: SqlWork) => void;
	  };

function runQueuedDropBatch(host: DropHost, fixture: DropFixture) {
	const root = createTestTempDirFromPath(join(tmpdir(), "queued-count-"));
	const path = join(root, "fixture.db");
	try {
		if (fixture.kind === "counted")
			copyFileSync(fixture.snapshotPath, path, constants.COPYFILE_FICLONE);
		const db = createTestDb(path);
		try {
			// Wrap preparations before projecting or queueing, so statements those
			// steps cache on this connection are counted when the drain reuses them.
			const countWork =
				fixture.kind === "counted" ? trackSqlWork(db) : undefined;
			if (fixture.kind === "cold") {
				seedHistory(db);
				// Seeding ends with the database's write-ahead log flushed into the
				// main file, so the file alone is a full copy. Copy it now, holding only
				// the historical rows and no live tags, so each counted run starts with
				// a fresh queue.
				copyFileSync(path, fixture.snapshotPath, constants.COPYFILE_FICLONE);
			}
			const count = fixture.kind === "cold" ? 160 : fixture.count;
			const batchedPi = fixture.kind === "counted" && host === "pi";
			const raw = history(host, count);
			const tagged = batchedPi
				? projectBatchedPi(raw, db)
				: project(host, raw, db, host === "pi");
			db.transaction(() => {
				for (const t of getTagsBySession(db, session).filter(
					(t) => t.type === "tool",
				))
					queuePendingOp(db, session, t.tagNumber, "drop");
			}).immediate();
			const exec = db.exec.bind(db);
			let commits = 0;
			db.exec = ((sql: string) => {
				const result = exec(sql);
				if (sql === "COMMIT") commits++;
				return result;
			}) as typeof db.exec;
			const drain = () => {
				expect(
					"apply" in tagged
						? tagged.apply()
						: applyPendingOperations(session, db, tagged.targets, new Set()),
				).toBe(true);
				tagged.commit();
			};
			const work: SqlWork = countWork ? countWork(drain) : new Map();
			if (!countWork) drain();
			// Chunks hold up to 64 operations. Pi's outer transaction turns them
			// into savepoints and commits the whole removal batch once.
			if (batchedPi) expect(commits).toBe(1);
			else if (count === 160) expect(commits).toBe(3);
			else expect(commits).toBe(count === 192 ? 3 : 12);
			expect(getPendingOps(db, session)).toEqual([]);
			expect(
				getTagsBySession(db, session).filter((t) => t.status === "dropped"),
			).toHaveLength(count);
			if (fixture.kind === "counted") fixture.verify?.(db, work);
			return work;
		} finally {
			db.close();
		}
	} finally {
		rmSync(root, { recursive: true, force: true });
	}
}

function totalWork(work: SqlWork, key: "calls" | "rows"): number {
	let total = 0;
	for (const entry of work.values()) total += entry[key];
	return total;
}

function assertGrowingQueriesUseIndexes(
	db: ContextDatabase,
	small: SqlWork,
	large: SqlWork,
) {
	for (const [sql, entry] of large) {
		// A batched IN query has a different SQL text at each size but only runs
		// once. Repeated SQL includes both per-drop writes and chunk transactions.
		if (entry.calls <= Math.max(1, small.get(sql)?.calls ?? 0)) continue;
		const plan = db.prepare(`EXPLAIN QUERY PLAN ${sql}`).all(...entry.args) as {
			detail: string;
		}[];
		const tagsOrQueueNames = new Set(["tags", "pending_ops"]);
		for (const [, alias] of sql.matchAll(
			/\b(?:FROM|JOIN|UPDATE)\s+(?:tags|pending_ops)\s+(?:AS\s+)?(\w+)/gi,
		))
			tagsOrQueueNames.add(alias.toLowerCase());
		const fullScans = plan.filter(({ detail }) => {
			const table = /^SCAN (?:TABLE )?(\w+)/i.exec(detail)?.[1]?.toLowerCase();
			return (
				table &&
				tagsOrQueueNames.has(table) &&
				!/\bUSING (?:COVERING )?INDEX\b/i.test(detail)
			);
		});
		expect(fullScans, `full table scan in growing SQL: ${sql}`).toEqual([]);
	}
}

for (const host of ["pi", "oc1", "oc2"] as const) {
	const boundedCommits = `queued batch ${host}: 160 drops have three bounded commits`;
	scaleTest(
		boundedCommits,
		() => {
			const root = createTestTempDirFromPath(join(tmpdir(), "queued-seed-"));
			try {
				const snapshotPath = join(root, "historical.db");
				runQueuedDropBatch(host, { kind: "cold", snapshotPath });
				const small = runQueuedDropBatch(host, {
					kind: "counted",
					count: 192,
					snapshotPath,
				});
				runQueuedDropBatch(host, {
					kind: "counted",
					count: 768,
					snapshotPath,
					verify: (db, large) => {
						// On this store layout Pi saves its record of removed calls in
						// fixed-size pieces, so the number of those writes follows the
						// record's size in bytes, not the number of drops exactly. They are
						// counted apart: with 4x the drops there may be at most 4x of them.
						const pieceWrites = (work: SqlWork) => {
							let calls = 0;
							for (const [sql, entry] of work)
								if (/^\s*INSERT INTO session_meta_chunks\b/i.test(sql))
									calls += entry.calls;
							return calls;
						};
						const smallPieces = pieceWrites(small);
						const largePieces = pieceWrites(large);
						const smallCalls = totalWork(small, "calls") - smallPieces;
						const largeCalls = totalWork(large, "calls") - largePieces;
						const smallRows = totalWork(small, "rows");
						const largeRows = totalWork(large, "rows");
						const counts = `192: ${smallCalls} statements + ${smallPieces} piece writes, ${smallRows} rows; 768: ${largeCalls} statements + ${largePieces} piece writes, ${largeRows} rows`;
						expect(largePieces, `piece writes; ${counts}`).toBeLessThanOrEqual(
							4 * smallPieces,
						);
						// With exact 64-op chunks, 4x drops also means 4x chunks.
						// Subtracting four times the small count leaves -3 times
						// the fixed work: three loads (queue, matching tags, and the
						// newest 20 tool tags). Pi adds two outer transaction commands
						// and the fixed statements that read and save which native calls
						// were removed for later replay (the piece writes aside).
						// This cannot see quadratic work done entirely in JavaScript.
						expect(
							largeCalls - 4 * smallCalls,
							`statement growth; ${counts}`,
						).toBe(-3 * (host === "pi" ? 17 : 3));
						expect(largeRows - 4 * smallRows, `row growth; ${counts}`).toBe(
							-3 * (host === "pi" ? 27 : 20),
						);
						assertGrowingQueriesUseIndexes(db, small, large);
					},
				});
			} finally {
				rmSync(root, { recursive: true, force: true });
			}
		},
		30_000,
	);

	test(`queued batch ${host}: SIGKILL before first wire mutation replays committed drops exactly once`, () => {
		const root = createTestTempDirFromPath(join(tmpdir(), "queued-crash-"));
		const path = join(root, "fixture.db");
		let db = createTestDb(path);
		const reference = createTestDb();
		try {
			const raw = history(host, 50, 3);
			const expected = structuredClone(raw);
			const original = project(host, raw, db);
			original.commit();
			const uninterrupted = project(host, expected, reference);
			for (const connection of [db, reference])
				connection
					.transaction(() => {
						for (const t of getTagsBySession(connection, session).filter(
							(t) => t.type === "tool",
						))
							queuePendingOp(connection, session, t.tagNumber, "drop");
					})
					.immediate();
			applyPendingOperations(
				session,
				reference,
				uninterrupted.targets,
				new Set(),
			);
			uninterrupted.commit();
			db.close();
			const input = join(root, "raw.json");
			writeFileSync(input, JSON.stringify(raw));
			const child = join(root, "crash.ts");
			const module = (path: string) =>
				JSON.stringify(new URL(path, import.meta.url).pathname);
			writeFileSync(
				child,
				`
import { readFileSync, writeSync } from 'node:fs';
import { Database } from ${module("../../plugin/src/shared/sqlite.ts")};
import { applyPendingOperations } from ${module("../../plugin/src/hooks/magic-context/apply-operations.ts")};
import { project, session } from ${module("../scripts/experiments/perf/queued-drops-fixture.ts")};
const db = new Database(${JSON.stringify(path)});
const raw = JSON.parse(readFileSync(${JSON.stringify(input)}, 'utf8'));
const live = project(${JSON.stringify(host)}, raw, db);
for (const target of live.targets.values()) {
  for (const method of ['drop', 'skeletonReal', 'skeletonStripped', 'editMarker', 'editMarkerStripped', 'setContent']) {
    if (typeof target[method] === 'function') target[method] = () => {
      writeSync(1, 'FIRST-WIRE-MUTATION\\n');
      process.kill(process.pid, 'SIGKILL');
      throw new Error('SIGKILL did not terminate');
    };
  }
}
applyPendingOperations(session, db, live.targets, new Set());
throw new Error('No mutation boundary reached');
`,
			);
			const result = Bun.spawnSync([process.execPath, child], {
				windowsHide: true,
				env: {
					...process.env,
					RUSTC_WRAPPER: "",
					CARGO_BUILD_RUSTC_WRAPPER: "",
				},
			});
			expect(result.signalCode).toBe("SIGKILL");
			expect(result.stdout.toString()).toContain("FIRST-WIRE-MUTATION");
			db = createTestDb(path);
			expect(getPendingOps(db, session)).toEqual([]);
			expect(
				getTagsBySession(db, session).filter((t) => t.status === "dropped"),
			).toHaveLength(50);
			const replay = project(host, raw, db);
			expect(applyFlushedStatuses(session, db, replay.targets)).toBe(true);
			expect(
				applyPendingOperations(session, db, replay.targets, new Set()),
			).toBe(false);
			replay.commit();
			expect(raw).toEqual(expected);
			const bytes = JSON.stringify(raw);
			const again = project(host, raw, db);
			applyFlushedStatuses(session, db, again.targets);
			again.commit();
			expect(JSON.stringify(raw)).toBe(bytes);
		} finally {
			db.close();
			reference.close();
			rmSync(root, { recursive: true, force: true });
		}
	}, 30_000);
}
