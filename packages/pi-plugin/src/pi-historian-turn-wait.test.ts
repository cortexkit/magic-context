import { expect, test } from "bun:test";
import { rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createSqliteTurnDatabase } from "@magic-context/core/shared/sqlite";
import {
	observeSqliteBusy,
	startSqliteRetryClock,
} from "../../plugin/src/shared/sqlite-busy-test-support";
import { startGatedSqliteLocker } from "../../plugin/src/shared/sqlite-write-locker-test-support";
import { createTestTempDirFromPath } from "../../plugin/src/shared/test-temp-dir";
import {
	inPiHistorianRootContext,
	waitForPiHistorianInTurn,
} from "./pi-historian-turn-wait";

async function underLock(
	run: (
		read: () => unknown,
		timeouts: number[],
		clock: ReturnType<typeof startSqliteRetryClock>,
	) => Promise<void>,
) {
	const dir = createTestTempDirFromPath(join(tmpdir(), "pi-historian-native-"));
	const path = join(dir, "context.db");
	let probeToRestore: ReturnType<typeof observeSqliteBusy> | undefined;
	let opened: ReturnType<typeof createSqliteTurnDatabase> | undefined;
	try {
		const probe = observeSqliteBusy(
			(sql, method) => sql === "SELECT * FROM t" && method === "get",
		);
		probeToRestore = probe;
		const db = createSqliteTurnDatabase(path);
		opened = db;
		db.exec(
			"PRAGMA journal_mode=DELETE; PRAGMA busy_timeout=900; CREATE TABLE t(value); INSERT INTO t VALUES(1)",
		);
		const read = db.prepare("SELECT * FROM t");
		const locker = await startGatedSqliteLocker(path, "exclusive");
		const clock = startSqliteRetryClock();
		try {
			await run(() => read.get(), probe.timeouts, clock);
		} finally {
			clock.restore();
			locker.release();
			expect(await locker.exited).toBe(0);
		}
		expect(read.get()).toEqual({ value: 1 });
	} finally {
		opened?.close();
		probeToRestore?.restore();
		rmSync(dir, { recursive: true, force: true });
	}
}

test("an awaited root historian shares the waiting turn's native deadline", async () => {
	await underLock(async (read, timeouts, clock) => {
		const gate = Promise.withResolvers<void>();
		const pending = inPiHistorianRootContext("waiting", async () => {
			await gate.promise;
			return read();
		});
		const waiting = waitForPiHistorianInTurn(
			"waiting",
			() => Math.max(0, 80 - performance.now()),
			() => pending,
		);
		try {
			await clock.advance(79);
			expect(() => inPiHistorianRootContext("waiting", read)).toThrow(
				/locked|busy/i,
			);
			expect(timeouts).toEqual([1]);
			await clock.advance(1);
			gate.resolve();
			await expect(waiting).rejects.toThrow(/locked|busy/i);
			expect(timeouts).toEqual([1, 0]);
		} finally {
			gate.resolve();
			await waiting.catch(() => {});
		}
	});
});

test("historian native waits keep background timeouts after a turn stops waiting", async () => {
	await underLock(async (read, timeouts) => {
		await expect(
			waitForPiHistorianInTurn(
				"background",
				() => 0,
				() => Promise.reject(new Error("turn ended")),
			),
		).rejects.toThrow("turn ended");
		expect(() => inPiHistorianRootContext("background", read)).toThrow(
			/locked|busy/i,
		);
		expect(timeouts).toEqual([900]);
	});
});

test("an older historian waiter cannot remove a newer turn's allowance", async () => {
	await underLock(async (read, timeouts) => {
		const older = Promise.withResolvers<void>();
		const newer = Promise.withResolvers<void>();
		const oldWait = waitForPiHistorianInTurn(
			"overlap",
			() => 900,
			() => older.promise,
		);
		const newWait = waitForPiHistorianInTurn(
			"overlap",
			() => 80,
			() => newer.promise,
		);
		try {
			older.resolve();
			await oldWait;
			expect(() => inPiHistorianRootContext("overlap", read)).toThrow(
				/locked|busy/i,
			);
			expect(timeouts).toEqual([80]);
		} finally {
			newer.resolve();
			await newWait;
		}
	});
});
