/// <reference types="bun-types" />

// The two readings that decide whether a store is new.
//
// - `storeHoldsNoTables` reads the store's own `main` schema: a TEMP table on a
//   prepared connection must not stand in for the store's ledger or tables.
// - `readMigrationGuardState` takes its second reading inside a write
//   transaction that it ends with ROLLBACK. It must leave every file of a store
//   that holds no tables byte-identical (a COMMIT on a 0-byte file would write
//   the database's first page), and a used store must not take the lock at all.

import { afterEach, describe, expect, it } from "bun:test";
import { createHash } from "node:crypto";
import { mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Database } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";
import {
    LATEST_SUPPORTED_VERSION,
    readMigrationGuardState,
    storeHoldsNoTables,
} from "./storage-db";

const LEDGER_SQL =
    "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, description TEXT NOT NULL, applied_at INTEGER NOT NULL)";
const TEMP_LEDGER_SQL =
    "CREATE TEMP TABLE schema_migrations (version INTEGER PRIMARY KEY, description TEXT NOT NULL, applied_at INTEGER NOT NULL)";

const tempDirs: string[] = [];

function makeDir(prefix: string): string {
    const dir = createTestTempDirFromPath(join(tmpdir(), prefix));
    tempDirs.push(dir);
    return dir;
}

/** A content hash of every file in `dir`, sidecars included. */
function snapshot(dir: string): Record<string, string> {
    return Object.fromEntries(
        readdirSync(dir)
            .sort()
            .map((name) => [
                name,
                createHash("sha256")
                    .update(readFileSync(join(dir, name)))
                    .digest("hex"),
            ]),
    );
}

afterEach(() => {
    for (const dir of tempDirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

describe("storeHoldsNoTables reads the main schema only", () => {
    function withConnection(setup: string[], check: (db: Database) => void): void {
        const db = new Database(":memory:");
        try {
            for (const sql of setup) db.exec(sql);
            check(db);
        } finally {
            closeQuietly(db);
        }
    }

    it("#given a main ledger with a row and an empty TEMP ledger #then the store is used", () => {
        withConnection(
            [
                LEDGER_SQL,
                "INSERT INTO main.schema_migrations VALUES (94, 'used', 1)",
                TEMP_LEDGER_SQL,
            ],
            (db) => expect(storeHoldsNoTables(db)).toBe(false),
        );
    });

    it("#given an empty main schema and a TEMP table #then the store holds no tables", () => {
        withConnection(["CREATE TEMP TABLE scratch (id INTEGER)"], (db) =>
            expect(storeHoldsNoTables(db)).toBe(true),
        );
    });

    it("#given an empty main schema and a TEMP ledger with a row #then the store holds no tables", () => {
        withConnection(
            [TEMP_LEDGER_SQL, "INSERT INTO temp.schema_migrations VALUES (94, 'temp', 1)"],
            (db) => expect(storeHoldsNoTables(db)).toBe(true),
        );
    });
});

describe("readMigrationGuardState", () => {
    const shapes = [
        { name: "a missing file", seed: (_path: string) => {} },
        { name: "a 0-byte file", seed: (path: string) => writeFileSync(path, new Uint8Array()) },
        { name: "an empty ledger in WAL mode", seed: (path: string) => seedLedger(path, "WAL") },
        {
            name: "an empty ledger in rollback-journal mode",
            seed: (path: string) => seedLedger(path, "DELETE"),
        },
    ] as const;

    function seedLedger(path: string, journal: string): void {
        const db = new Database(path);
        try {
            db.exec(`PRAGMA journal_mode=${journal}`);
            db.exec(LEDGER_SQL);
        } finally {
            closeQuietly(db);
        }
    }

    for (const shape of shapes) {
        it(`#given ${shape.name} #then the reading under the write lock says new and leaves every file byte-identical`, () => {
            const dir = makeDir("storage-locked-reading-");
            const path = join(dir, "context.db");
            shape.seed(path);
            const db = new Database(path);
            try {
                db.exec("PRAGMA busy_timeout=0");
                // The openers read the schema (their schema-version check) before
                // this reading; the first read of a WAL store creates its -wal
                // and -shm files.
                db.prepare("SELECT 1 FROM main.sqlite_master LIMIT 1").all();
                const before = snapshot(dir);
                expect(readMigrationGuardState(db, path, LATEST_SUPPORTED_VERSION).store).toBe(
                    "new",
                );
                expect(db.inTransaction).toBe(false);
                expect(snapshot(dir)).toEqual(before);
            } finally {
                closeQuietly(db);
            }
        });
    }

    it("#given a store that holds tables #then it is used and no write lock is taken", () => {
        const dir = makeDir("storage-locked-reading-used-");
        mkdirSync(dir, { recursive: true });
        const path = join(dir, "context.db");
        const seed = new Database(path);
        seed.exec("CREATE TABLE session_notes (id INTEGER PRIMARY KEY)");
        closeQuietly(seed);
        const db = new Database(path);
        const executed: string[] = [];
        const exec = db.exec.bind(db);
        db.exec = ((sql: string) => {
            executed.push(sql);
            return exec(sql);
        }) as typeof db.exec;
        try {
            expect(readMigrationGuardState(db, path, LATEST_SUPPORTED_VERSION).store).toBe("used");
            expect(executed).toEqual([]);
        } finally {
            closeQuietly(db);
        }
    });
});
