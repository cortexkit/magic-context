import { expect, test } from "bun:test";
import { join } from "node:path";
import {
	closeDatabase,
	openDatabaseAsync,
} from "@magic-context/core/features/magic-context/storage-db";
import { Database } from "@magic-context/core/shared/sqlite";
import { createTestTempDir } from "../../plugin/src/shared/test-temp-dir";

// The Pi host opens context.db through the shared async opener with native
// turn deadlines. On macOS that connection must carry checkpoint_fullfsync=ON;
// elsewhere the opener must issue no checkpoint pragma at all.

function readCheckpointFullfsync(db: Database): number | undefined {
	return (
		db.prepare("PRAGMA checkpoint_fullfsync").get() as {
			checkpoint_fullfsync?: number;
		}
	).checkpoint_fullfsync;
}

function readBackendDefault(): number | undefined {
	const { dir, cleanup } = createTestTempDir("mc-pi-fullfsync-default-");
	const db = new Database(join(dir, "default.db"));
	try {
		return readCheckpointFullfsync(db);
	} finally {
		db.close();
		cleanup();
	}
}

test("the Pi opener reports checkpoint_fullfsync=1 for an injected darwin platform", async () => {
	const { dir, cleanup } = createTestTempDir("mc-pi-fullfsync-darwin-");
	try {
		const db = await openDatabaseAsync({
			dbPath: join(dir, "context.db"),
			nativeTurnDeadlines: true,
			platform: "darwin",
		});
		if (!db)
			throw new Error("openDatabaseAsync returned null for the darwin fixture");
		expect(readCheckpointFullfsync(db)).toBe(1);
	} finally {
		await closeDatabase();
		cleanup();
	}
});

test("the Pi opener leaves the backend default for an injected linux platform", async () => {
	const backendDefault = readBackendDefault();
	const { dir, cleanup } = createTestTempDir("mc-pi-fullfsync-linux-");
	try {
		const db = await openDatabaseAsync({
			dbPath: join(dir, "context.db"),
			nativeTurnDeadlines: true,
			platform: "linux",
		});
		if (!db)
			throw new Error("openDatabaseAsync returned null for the linux fixture");
		expect(readCheckpointFullfsync(db)).toBe(backendDefault);
	} finally {
		await closeDatabase();
		cleanup();
	}
});
