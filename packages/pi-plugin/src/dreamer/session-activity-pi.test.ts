import { expect, test } from "bun:test";
import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { readSessionActivity } from "@magic-context/core/features/magic-context/session-activity";
import { initializeDatabase } from "@magic-context/core/features/magic-context/storage";
import { setHarness } from "@magic-context/core/shared/harness";
import { Database } from "@magic-context/core/shared/sqlite";
import { createTestTempDirFromPath } from "../../../plugin/src/shared/test-temp-dir";
import {
	backfillPiSessionActivity,
	latestPiMessageTime,
	observePiMessageActivity,
	runPiStartupSessionBackfills,
} from "./session-activity-pi";

function writeSessionJsonl(path: string, timestamps: number[]): void {
	writeFileSync(
		path,
		[
			JSON.stringify({ type: "session", timestamp: "2020-01-01T00:00:00Z" }),
			...timestamps.map((timestamp, index) =>
				JSON.stringify({
					type: "message",
					message: {
						timestamp,
						role: index % 2 === 0 ? "user" : "assistant",
					},
				}),
			),
		].join("\n"),
	);
}

test("Pi/OMP message feed and JSONL entry backfill use message timestamps", async () => {
	const dir = createTestTempDirFromPath(join(tmpdir(), "pi-activity-"));
	const db = new Database(":memory:");
	try {
		db.exec(`CREATE TABLE schema_migrations_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
			CREATE TABLE session_projects(session_id TEXT, harness TEXT, project_path TEXT, updated_at INTEGER);`);
		const path = join(dir, "session.jsonl");
		writeSessionJsonl(path, [100, 200]);
		expect(await latestPiMessageTime(path)).toBe(200);
		for (const harness of ["pi", "omp"]) {
			db.prepare(
				"INSERT INTO session_projects VALUES (?, ?, '/repo', 900)",
			).run(`${harness}-session`, harness);
			await backfillPiSessionActivity(
				db,
				harness,
				new Map([[`${harness}-session`, path]]),
			);
			expect(readSessionActivity(db, `${harness}-session`)).toBe(200);
		}
		observePiMessageActivity(db, "live");
		expect(readSessionActivity(db, "live")).toBeGreaterThan(200);
	} finally {
		db.close();
		rmSync(dir, { recursive: true, force: true });
	}
});

test("backfillPiSessionActivity does not invoke lazy loader when already completed or when no rows exist", async () => {
	const dir = createTestTempDirFromPath(join(tmpdir(), "pi-activity-lazy-"));
	const db = new Database(":memory:");
	try {
		db.exec(`CREATE TABLE schema_migrations_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
			CREATE TABLE session_projects(session_id TEXT, harness TEXT, project_path TEXT, updated_at INTEGER);`);
		const path = join(dir, "session.jsonl");
		writeSessionJsonl(path, [100, 250]);

		// Case 1: no session_projects rows for harness -> loader never called.
		let loaderCalls = 0;
		await backfillPiSessionActivity(db, "pi", async () => {
			loaderCalls++;
			return new Map([["s1", path]]);
		});
		expect(loaderCalls).toBe(0);

		// Case 2: completion marker already exists -> loader never called even when rows exist.
		db.prepare("INSERT INTO session_projects VALUES (?, ?, '/repo', 900)").run(
			"s1",
			"pi",
		);
		await backfillPiSessionActivity(db, "pi", async () => {
			loaderCalls++;
			return new Map([["s1", path]]);
		});
		expect(loaderCalls).toBe(0);

		// Case 3: fresh harness with rows -> loader called once and memoized across multiple sessions.
		const path2 = join(dir, "session2.jsonl");
		writeSessionJsonl(path2, [300, 450]);
		db.prepare("INSERT INTO session_projects VALUES (?, ?, '/repo', 900)").run(
			"omp-1",
			"omp",
		);
		db.prepare("INSERT INTO session_projects VALUES (?, ?, '/repo', 900)").run(
			"omp-2",
			"omp",
		);
		await backfillPiSessionActivity(db, "omp", async () => {
			loaderCalls++;
			return new Map([
				["omp-1", path],
				["omp-2", path2],
			]);
		});
		expect(loaderCalls).toBe(1);
		expect(readSessionActivity(db, "omp-1")).toBe(250);
		expect(readSessionActivity(db, "omp-2")).toBe(450);

		// Re-running after completion calls loader 0 additional times.
		await backfillPiSessionActivity(db, "omp", async () => {
			loaderCalls++;
			return new Map();
		});
		expect(loaderCalls).toBe(1);
	} finally {
		db.close();
		rmSync(dir, { recursive: true, force: true });
	}
});

test("runPiStartupSessionBackfills lists sessions once on first boot and zero times once both backfills are complete", async () => {
	const dir = createTestTempDirFromPath(join(tmpdir(), "pi-startup-backfill-"));
	const projectDir = join(dir, "project-a");
	mkdirSync(projectDir, { recursive: true });
	const sessionPath = join(dir, "s-first.jsonl");
	writeSessionJsonl(sessionPath, [1000, 2500]);

	const db = new Database(":memory:");
	initializeDatabase(db);
	setHarness("pi");
	try {
		let listCalls = 0;
		const listSessions = async () => {
			listCalls++;
			return [{ id: "s-first", cwd: projectDir, path: sessionPath }];
		};

		// First boot: both project backfill and activity backfill run, sharing a single listSessions() call.
		await runPiStartupSessionBackfills(db, "pi", {
			allowHomeProject: false,
			listSessions,
		});
		expect(listCalls).toBe(1);
		expect(readSessionActivity(db, "s-first")).toBe(2500);
		expect(
			db
				.prepare(
					"SELECT session_id, harness FROM session_projects WHERE session_id = 's-first'",
				)
				.get(),
		).toEqual({ session_id: "s-first", harness: "pi" });

		// Second boot: both backfills are already completed -> 0 listSessions() calls.
		await runPiStartupSessionBackfills(db, "pi", {
			allowHomeProject: false,
			listSessions,
		});
		expect(listCalls).toBe(1);
	} finally {
		db.close();
		rmSync(dir, { recursive: true, force: true });
	}
});
