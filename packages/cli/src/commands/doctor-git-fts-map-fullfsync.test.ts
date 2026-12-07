import { expect, test } from "bun:test";
import { mkdirSync, readdirSync, rmSync } from "node:fs";
import { join } from "node:path";
import { upsertCommits } from "@magic-context/core/features/magic-context/git-commits/storage-git-commits";
import { runMigrations } from "@magic-context/core/features/magic-context/migrations";
import { GIT_FTS_MAP_DISAGREEMENT_SQL } from "@magic-context/core/features/magic-context/migration-v95-perf-indexes";
import { initializeDatabase } from "@magic-context/core/features/magic-context/storage-db";
import { Database } from "@magic-context/core/shared/sqlite";
import { createTestTempDir } from "../../../plugin/src/shared/test-temp-dir";
import { runDoctorGitFtsMap } from "./doctor-git-fts-map";

// The offline FTS-map repair opens context.db through the raw opener (it must
// not mint the store UUID before backup), so it takes only the macOS
// checkpoint pragma. The injected verify hook below reads the pragma back on
// the repair's own live connection, inside its write transaction.

function setupStores(data: string): void {
    mkdirSync(data);
    const db = new Database(join(data, "context.db"));
    initializeDatabase(db);
    runMigrations(db);
    upsertCommits(db, "project", [
        { sha: "sha-a", shortSha: "a", message: "old cache", author: "fixture", committedAtMs: 1 },
    ]);
    db.exec(
        "INSERT INTO git_commits_fts(rowid,sha,project_path,message) VALUES(7,123,'project','numeric legacy'); INSERT INTO git_commit_fts_rowid_map VALUES(7,123)",
    );
    db.close();
    const store = new Database(join(data, "store.db"));
    store.exec("CREATE TABLE pair(value TEXT); INSERT INTO pair VALUES('unchanged store')");
    store.close();
}

function repairWithPragmaCapture(
    data: string,
    platform: NodeJS.Platform,
): { exit: number; observed: number | undefined } {
    let observed: number | undefined;
    const exit = runDoctorGitFtsMap(
        { repair: true, platform },
        {
            storageDir: data,
            inspectHolders: () => ({ safe: true, blockers: [] }),
            print: () => {},
            verify: (db) => {
                observed = (
                    db.prepare("PRAGMA checkpoint_fullfsync").get() as {
                        checkpoint_fullfsync?: number;
                    }
                ).checkpoint_fullfsync;
                if (db.prepare(GIT_FTS_MAP_DISAGREEMENT_SQL).get()) {
                    throw new Error("git FTS map verification failed; repair rolled back");
                }
            },
        },
    );
    return { exit, observed };
}

function readBackendDefault(data: string): number | undefined {
    const db = new Database(join(data, "default.db"));
    try {
        return (
            db.prepare("PRAGMA checkpoint_fullfsync").get() as {
                checkpoint_fullfsync?: number;
            }
        ).checkpoint_fullfsync;
    } finally {
        db.close();
    }
}

test("git FTS-map repair holds checkpoint_fullfsync=1 on its write connection on darwin", () => {
    const { dir, cleanup } = createTestTempDir("git-fts-map-fullfsync-");
    const data = join(dir, "data");
    try {
        setupStores(data);
        const { exit, observed } = repairWithPragmaCapture(data, "darwin");
        expect(exit).toBe(0);
        expect(observed).toBe(1);
        expect(readdirSync(join(data, "backups"))).toHaveLength(1);
    } finally {
        cleanup();
    }
});

test("git FTS-map repair issues no checkpoint pragma for other platforms", () => {
    const { dir, cleanup } = createTestTempDir("git-fts-map-fullfsync-");
    const data = join(dir, "data");
    try {
        setupStores(data);
        const backendDefault = readBackendDefault(data);
        const { exit, observed } = repairWithPragmaCapture(data, "linux");
        expect(exit).toBe(0);
        // No pragma issued: the repair connection keeps its backend default.
        expect(observed).toBe(backendDefault);
    } finally {
        cleanup();
    }
});
