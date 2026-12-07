import { afterEach, describe, expect, it } from "bun:test";
import { rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { LATEST_SUPPORTED_VERSION } from "@magic-context/core/features/magic-context/storage-db";
import { Database } from "@magic-context/core/shared/sqlite";
import { createTestTempDirFromPath } from "../../../plugin/src/shared/test-temp-dir";
import { openExistingContextDatabase } from "./database-access";

const tempDirs: string[] = [];

function tempDir(): string {
    const path = createTestTempDirFromPath(join(tmpdir(), "mc-cli-fullfsync-"));
    tempDirs.push(path);
    return path;
}

function createVersionedDatabase(path: string, version: number): void {
    const db = new Database(path);
    db.exec("CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY)");
    db.prepare("INSERT INTO schema_migrations (version) VALUES (?)").run(version);
    db.close();
}

function readCheckpointFullfsync(db: Database): number | undefined {
    return (
        db.prepare("PRAGMA checkpoint_fullfsync").get() as {
            checkpoint_fullfsync?: number;
        }
    ).checkpoint_fullfsync;
}

function readBackendDefault(): number | undefined {
    const db = new Database(join(tempDir(), "default.db"));
    try {
        return readCheckpointFullfsync(db);
    } finally {
        db.close();
    }
}

afterEach(() => {
    for (const path of tempDirs.splice(0)) rmSync(path, { recursive: true, force: true });
});

describe("CLI context database checkpoint pragma", () => {
    it("reports checkpoint_fullfsync=1 for an injected darwin platform", () => {
        const path = join(tempDir(), "context.db");
        createVersionedDatabase(path, LATEST_SUPPORTED_VERSION);

        const db = openExistingContextDatabase(path, { readonly: false, platform: "darwin" });
        if (!db) throw new Error("openExistingContextDatabase returned null");
        try {
            expect(readCheckpointFullfsync(db)).toBe(1);
        } finally {
            db?.close();
        }
    });

    it("leaves the backend default for an injected linux platform", () => {
        const backendDefault = readBackendDefault();
        const path = join(tempDir(), "context.db");
        createVersionedDatabase(path, LATEST_SUPPORTED_VERSION);

        const db = openExistingContextDatabase(path, { readonly: false, platform: "linux" });
        if (!db) throw new Error("openExistingContextDatabase returned null");
        try {
            expect(readCheckpointFullfsync(db)).toBe(backendDefault);
        } finally {
            db?.close();
        }
    });
});
