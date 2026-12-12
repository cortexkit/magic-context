import { expect, it, mock, spyOn } from "bun:test";
import { join } from "node:path";
import { appendCompartments } from "@magic-context/core/features/magic-context/compartment-storage";
import { sessionDecisionCalibration } from "@magic-context/core/features/magic-context/session-decision-calibration";
import { getOrCreateSessionMeta } from "@magic-context/core/features/magic-context/storage";
import * as logger from "@magic-context/core/shared/logger";
import { Database } from "@magic-context/core/shared/sqlite";
import {
	cleanupTestTempDir,
	createTestTempDir,
} from "@magic-context/core/shared/test-temp-dir";
import { startSqliteRetryClock } from "../../plugin/src/shared/sqlite-busy-test-support";
import { handlePiCloneSessionStart } from "./clone-inheritance";
import {
	clearContextHandlerSession,
	registerPiContextHandler,
} from "./context-handler";
import { recordPiSpawnedSession } from "./pi-agent-identity";
import { PI_CONTEXT_BUDGET } from "./pi-context-budget";
import {
	assistantMessage,
	createFakePi,
	createTestDb,
	fakeContext,
	type PiMessage,
	userMessage,
} from "./test-utils.test";

const spawned = { agent: { kind: "sub" } };
const deferred =
	"Oh My Pi spawned session: identity write deferred (storage busy)";
const history = "History retained from the original session";
const compartment = {
	sequence: 1,
	startMessage: 1,
	endMessage: 2,
	startMessageId: "entry-1",
	endMessageId: "entry-2",
	title: "Original history",
	content: history,
	p1: history,
};

function fixture(sessionId: string) {
	const { dir } = createTestTempDir("pi-agent-identity-");
	const path = join(dir, "context.db");
	const db = createTestDb(path);
	const locker = new Database(path);
	db.exec("PRAGMA busy_timeout=1");
	const pi = createFakePi();
	const run = mock(async () => ({
		ok: false as const,
		error: "No provider in this fixture",
		durationMs: 0,
	}));
	registerPiContextHandler(pi.pi as never, {
		db,
		injection: { injectionBudgetTokens: 10_000 },
		historian: {
			runner: { harness: "pi", run } as never,
			model: "fixture/model",
			historianChunkTokens: 10_000,
			executeThresholdPercentage: 80,
			protectedTags: 0,
		},
	});
	const handle = pi.handlers.get("context") as (
		event: { messages: PiMessage[] },
		ctx: unknown,
	) => Promise<{ messages: PiMessage[] }>;
	const raw = [
		userMessage("The original request", 1),
		assistantMessage("The original reply", 2),
		userMessage("The next request", 3),
	];
	const ids = ["entry-1", "entry-2", "entry-3"];
	const ctx = fakeContext(sessionId, dir, ids, raw);
	const log = spyOn(logger, "sessionLog");
	return {
		db,
		locker,
		log,
		run,
		branch: ctx.sessionManager.getBranch,
		async pass() {
			return handle(
				{ messages: structuredClone(raw) },
				{
					...ctx,
					model: {
						provider: "anthropic",
						id: "claude-sonnet-5.5",
						contextWindow: 100_000,
					},
					getSystemPrompt: () => "Standalone fixture system prompt",
				},
			);
		},
		role() {
			return db
				.prepare("SELECT is_subagent FROM session_meta WHERE session_id=?")
				.get(sessionId);
		},
		close() {
			log.mockRestore();
			locker.close();
			clearContextHandlerSession(sessionId);
			db.close();
			cleanupTestTempDir(dir);
		},
	};
}

type Fixture = ReturnType<typeof fixture>;

function expectSubagentPass(f: Fixture, output: { messages: PiMessage[] }) {
	expect(f.role()).toEqual({ is_subagent: 1 });
	expect(JSON.stringify(output.messages)).not.toContain("<session-history");
	expect(
		f.log.mock.calls.some(([, line]) =>
			line.startsWith("historian trigger eval:"),
		),
	).toBe(false);
	expect(f.run).not.toHaveBeenCalled();
}

it("admits a spawned session as a subagent when both lifecycle writes were busy", async () => {
	const sessionId = "spawned-identity-admit";
	const f = fixture(sessionId);
	try {
		f.locker.exec("BEGIN IMMEDIATE");
		recordPiSpawnedSession(f.db, sessionId, spawned);
		// A later event need not expose the original spawned agent context.
		recordPiSpawnedSession(f.db, sessionId, {});
		expect(
			f.log.mock.calls.filter(([, line]) => line === deferred),
		).toHaveLength(2);
		expect(f.role()).toBeNull();
		f.locker.exec("ROLLBACK");

		expectSubagentPass(f, await f.pass());
	} finally {
		f.close();
	}
});

it("refuses a first pass that stays busy and records the pending identity on the next admission", async () => {
	const sessionId = "spawned-identity-refuse";
	const f = fixture(sessionId);
	try {
		// With the row already present, the earlier system-prompt metadata read
		// doesn't need the writer. Contention reaches the admission BEGIN.
		getOrCreateSessionMeta(f.db, sessionId);
		f.locker.exec("BEGIN IMMEDIATE");
		recordPiSpawnedSession(f.db, sessionId, spawned);
		recordPiSpawnedSession(f.db, sessionId, spawned);
		const clock = startSqliteRetryClock();
		const exec = f.db.exec.bind(f.db);
		let busyBegins = 0;
		const witness = spyOn(f.db, "exec").mockImplementation((sql, ...args) => {
			try {
				return exec(sql, ...args);
			} catch (error) {
				if (sql === "BEGIN IMMEDIATE") {
					busyBegins++;
					clock.elapse(PI_CONTEXT_BUDGET.writerMs);
				}
				throw error;
			}
		});
		try {
			await expect(f.pass()).rejects.toMatchObject({ code: "PI_STORAGE_BUSY" });
			expect(busyBegins).toBe(1);
			expect(f.role()).toEqual({ is_subagent: 0 });
		} finally {
			witness.mockRestore();
			clock.restore();
		}
		f.locker.exec("ROLLBACK");
		expectSubagentPass(f, await f.pass());
	} finally {
		f.close();
	}
});

it("keeps the spawned identity pending if writer admission rolls back after the write", async () => {
	const sessionId = "spawned-identity-rollback";
	const f = fixture(sessionId);
	try {
		getOrCreateSessionMeta(f.db, sessionId);
		f.locker.exec("BEGIN IMMEDIATE");
		recordPiSpawnedSession(f.db, sessionId, spawned);
		f.locker.exec("ROLLBACK");

		let failedCommits = 0;
		const exec = f.db.exec.bind(f.db);
		const witness = spyOn(f.db, "exec").mockImplementation((sql, ...args) => {
			if (sql === "COMMIT" && failedCommits === 0) {
				expect(f.role()).toEqual({ is_subagent: 1 });
				failedCommits++;
				throw Object.assign(new Error("fixture failed COMMIT"), {
					code: "SQLITE_BUSY",
				});
			}
			return exec(sql, ...args);
		});
		try {
			await expect(f.pass()).rejects.toMatchObject({ code: "PI_STORAGE_BUSY" });
			expect(failedCommits).toBe(1);
			expect(f.role()).toEqual({ is_subagent: 0 });
		} finally {
			witness.mockRestore();
		}
		expectSubagentPass(f, await f.pass());
	} finally {
		f.close();
	}
});

for (const source of ["existing compartments", "clone inheritance"] as const) {
	it(`keeps a pending spawned identity primary with ${source}`, async () => {
		const sessionId = `spawned-identity-${source}`;
		const f = fixture(sessionId);
		try {
			f.locker.exec("BEGIN IMMEDIATE");
			recordPiSpawnedSession(f.db, sessionId, spawned);
			f.locker.exec("ROLLBACK");
			if (source === "existing compartments") {
				appendCompartments(f.db, sessionId, [compartment]);
			} else {
				const parent = "8dc18268-296c-4807-a1ab-97e28a03d6b3";
				appendCompartments(f.db, parent, [compartment]);
				const result = await handlePiCloneSessionStart(
					{},
					{
						sessionManager: {
							getSessionId: () => sessionId,
							getHeader: () => ({ parentSession: parent }),
							getBranch: f.branch,
						},
					},
					{ db: f.db, signalPendingMarker: () => {} },
				);
				expect(result).toMatchObject({
					kind: "migrated",
					compartmentsCopied: 1,
				});
			}
			const output = await f.pass();
			expect(f.role()).toEqual({ is_subagent: 0 });
			expect(JSON.stringify(output.messages)).toContain(history);
			expect(
				f.log.mock.calls.filter(([, line]) => line.endsWith(": kept primary")),
			).toHaveLength(1);
		} finally {
			f.close();
		}
	});
}

it("surfaces a non-busy error from recording the spawned identity", () => {
	const sessionId = "spawned-identity-constraint";
	const f = fixture(sessionId);
	try {
		getOrCreateSessionMeta(f.db, sessionId);
		f.db.exec(`CREATE TEMP TRIGGER reject_subagent_identity BEFORE UPDATE OF is_subagent ON session_meta
			BEGIN SELECT RAISE(ABORT, 'fixture rejected subagent identity'); END`);
		expect(() => recordPiSpawnedSession(f.db, sessionId, spawned)).toThrow(
			"fixture rejected subagent identity",
		);
		expect(
			f.log.mock.calls.filter(([, line]) => line === deferred),
		).toHaveLength(0);
	} finally {
		f.close();
	}
});

it("keeps an existing pending identity when its retry raises a non-busy error", () => {
	const sessionId = "spawned-identity-pending-constraint";
	const f = fixture(sessionId);
	try {
		getOrCreateSessionMeta(f.db, sessionId);
		f.locker.exec("BEGIN IMMEDIATE");
		recordPiSpawnedSession(f.db, sessionId, spawned);
		f.locker.exec("ROLLBACK");
		f.db.exec(`CREATE TEMP TRIGGER reject_subagent_identity BEFORE UPDATE OF is_subagent ON session_meta
			BEGIN SELECT RAISE(ABORT, 'fixture rejected pending subagent identity'); END`);
		const main = { agent: { kind: "main" } };
		expect(() => recordPiSpawnedSession(f.db, sessionId, main)).toThrow(
			"fixture rejected pending subagent identity",
		);
		expect(f.role()).toEqual({ is_subagent: 0 });
		f.db.exec("DROP TRIGGER reject_subagent_identity");
		recordPiSpawnedSession(f.db, sessionId, main);
		expect(f.role()).toEqual({ is_subagent: 1 });
	} finally {
		f.close();
	}
});

it("does not add SQL to an ordinary primary session's writer admission", async () => {
	const sessionId = "spawned-identity-ordinary-primary";
	const f = fixture(sessionId);
	getOrCreateSessionMeta(f.db, sessionId);
	const admission: string[] = [];
	let withinAdmission = false;
	const exec = f.db.exec.bind(f.db);
	const prepare = f.db.prepare.bind(f.db);
	const execSpy = spyOn(f.db, "exec").mockImplementation((sql, ...args) => {
		const result = exec(sql, ...args);
		if (sql === "BEGIN IMMEDIATE" && admission.length === 0)
			withinAdmission = true;
		if (withinAdmission) admission.push(sql);
		if (sql === "COMMIT" || sql === "ROLLBACK") withinAdmission = false;
		return result;
	});
	const prepareSpy = spyOn(f.db, "prepare").mockImplementation((sql) => {
		const stmt = prepare(sql);
		return new Proxy(stmt, {
			get(target, property) {
				const value = Reflect.get(target, property, target);
				if (typeof value !== "function") return value;
				return (...args: unknown[]) => {
					if (
						withinAdmission &&
						["get", "all", "run", "values"].includes(String(property))
					)
						admission.push(sql);
					return Reflect.apply(value, target, args);
				};
			},
		});
	});
	try {
		const output = await f.pass();
		expect(output.messages).toBeArray();
		expect(f.role()).toEqual({ is_subagent: 0 });
		// A primary pass reaches the historian's trigger check; a child must skip it.
		expect(
			f.log.mock.calls.some(([, line]) =>
				line.startsWith("historian trigger eval:"),
			),
		).toBe(true);
		expect(admission).toEqual([
			"BEGIN IMMEDIATE",
			expect.stringContaining("INSERT INTO context_privilege_state"),
			expect.stringMatching(
				/^SELECT .* FROM session_meta WHERE session_id = \?$/s,
			),
			"UPDATE context_privilege_state SET enabled = 0 WHERE id = 1",
			"COMMIT",
		]);
		console.log(`Primary admission statements: ${admission.length}`);
	} finally {
		prepareSpy.mockRestore();
		execSpy.mockRestore();
		f.close();
	}
});

it("adopts a switching Pi model from the single writer admission SELECT", async () => {
	const sessionId = "switching-model-admission";
	const f = fixture(sessionId);
	getOrCreateSessionMeta(f.db, sessionId);
	const prior = sessionDecisionCalibration(f.db, sessionId, {
		bustPermitted: true,
		modelKey: "gateway/gpt-5",
	});
	expect(prior.modelKey).toBe("gateway/gpt-5");
	const reads: string[] = [];
	let withinAdmission = false;
	let committedModel: string | undefined;
	const exec = f.db.exec.bind(f.db);
	const prepare = f.db.prepare.bind(f.db);
	const execSpy = spyOn(f.db, "exec").mockImplementation((sql, ...args) => {
		const result = exec(sql, ...args);
		if (sql === "BEGIN IMMEDIATE" && committedModel === undefined)
			withinAdmission = true;
		if (withinAdmission && sql === "COMMIT") {
			withinAdmission = false;
			committedModel = sessionDecisionCalibration(f.db, sessionId).modelKey;
		}
		return result;
	});
	const prepareSpy = spyOn(f.db, "prepare").mockImplementation((sql) => {
		if (withinAdmission && /^SELECT\b/.test(sql)) reads.push(sql);
		return prepare(sql);
	});
	try {
		expect((await f.pass()).messages).toBeArray();
		// Check the model at commit, before later passes or readers could adopt it.
		expect(committedModel).toBe("anthropic/claude-sonnet-5.5");
		expect(reads).toEqual([
			expect.stringMatching(
				/^SELECT .*deferred_execute_state FROM session_meta WHERE session_id = \?$/s,
			),
		]);
	} finally {
		prepareSpy.mockRestore();
		execSpy.mockRestore();
		f.close();
	}
});
