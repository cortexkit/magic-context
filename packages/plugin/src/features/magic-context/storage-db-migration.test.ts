import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import {
    existsSync,
    mkdirSync,
    readdirSync,
    readFileSync,
    renameSync,
    rmdirSync,
    rmSync,
    statSync,
    writeFileSync,
} from "node:fs";
import * as os from "node:os";
import { join } from "node:path";
import { Database } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";
import { closeDatabase, openCurrentDatabase, openDatabase, openDatabaseAsync } from "./storage-db";

/**
 * End-to-end migration tests for the legacy → cortexkit shared-storage
 * relocation. These tests exercise the real openDatabase() entry point
 * because that's where the migration is wired and where regressions would
 * actually manifest.
 *
 * Each test isolates the home directory via XDG_DATA_HOME so production
 * data is never touched, and closes the in-process DB cache between tests
 * so the next test starts from a clean slate.
 */
describe("storage-db legacy migration", () => {
    let tmpRoot: string;
    let savedXdg: string | undefined;

    beforeEach(() => {
        tmpRoot = createTestTempDirFromPath(join(os.tmpdir(), "magic-context-migration-test-"));
        savedXdg = process.env.XDG_DATA_HOME;
        process.env.XDG_DATA_HOME = tmpRoot;
        // Make sure prior test runs haven't left an in-process DB handle for
        // the (different) production path.
        closeDatabase();
    });

    afterEach(() => {
        closeDatabase();
        if (savedXdg !== undefined) {
            if (savedXdg === undefined) delete process.env.XDG_DATA_HOME;
            else process.env.XDG_DATA_HOME = savedXdg;
        } else {
            delete process.env.XDG_DATA_HOME;
        }
        try {
            try {
                rmSync(tmpRoot, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
            } catch {
                /* Ignore EBUSY on Windows */
            }
        } catch {
            // Non-fatal — tests on locked Windows file handles can leave temp
            // dirs that the OS will clean up later.
        }
    });

    test("opens fresh DB at new shared cortexkit path when no legacy data exists", () => {
        const db = openDatabase();
        expect(db).toBeDefined();

        const sharedDbPath = join(tmpRoot, "cortexkit", "magic-context", "context.db");
        expect(existsSync(sharedDbPath)).toBe(true);

        // Schema must be initialized
        const tables = db
            .prepare("SELECT name FROM sqlite_master WHERE type='table'")
            .all() as Array<{
            name: string;
        }>;
        const tableNames = new Set(tables.map((t) => t.name));
        expect(tableNames.has("tags")).toBe(true);
        expect(tableNames.has("memories")).toBe(true);
        expect(tableNames.has("compartments")).toBe(true);
    });

    test("copies legacy DB to new shared path on first open", () => {
        // Seed a legacy DB with a recognizable row
        const legacyDir = join(tmpRoot, "opencode", "storage", "plugin", "magic-context");
        mkdirSync(legacyDir, { recursive: true });
        const legacyDbPath = join(legacyDir, "context.db");
        const seed = new Database(legacyDbPath);
        seed.run("CREATE TABLE migration_canary (id INTEGER PRIMARY KEY, payload TEXT)");
        seed.run("INSERT INTO migration_canary (payload) VALUES ('legacy-data')");
        closeQuietly(seed);

        const sharedDbPath = join(tmpRoot, "cortexkit", "magic-context", "context.db");
        expect(existsSync(sharedDbPath)).toBe(false); // pre-condition

        const db = openDatabase();
        expect(db).toBeDefined();
        expect(existsSync(sharedDbPath)).toBe(true);

        // The canary row must have survived migration
        const rows = db.prepare("SELECT payload FROM migration_canary").all() as Array<{
            payload: string;
        }>;
        expect(rows).toHaveLength(1);
        expect(rows[0].payload).toBe("legacy-data");

        // Legacy file is left in place as a backup (we never auto-delete).
        expect(existsSync(legacyDbPath)).toBe(true);
    });

    test("does not overwrite existing shared DB even if legacy DB exists", () => {
        // Seed both: shared DB has fresh data, legacy DB has stale data.
        const sharedDir = join(tmpRoot, "cortexkit", "magic-context");
        mkdirSync(sharedDir, { recursive: true });
        const sharedDbPath = join(sharedDir, "context.db");
        const sharedSeed = new Database(sharedDbPath);
        sharedSeed.run("CREATE TABLE source_marker (which TEXT)");
        sharedSeed.run("INSERT INTO source_marker VALUES ('shared')");
        closeQuietly(sharedSeed);

        const legacyDir = join(tmpRoot, "opencode", "storage", "plugin", "magic-context");
        mkdirSync(legacyDir, { recursive: true });
        const legacyDbPath = join(legacyDir, "context.db");
        const legacySeed = new Database(legacyDbPath);
        legacySeed.run("CREATE TABLE source_marker (which TEXT)");
        legacySeed.run("INSERT INTO source_marker VALUES ('legacy')");
        closeQuietly(legacySeed);

        const db = openDatabase();
        const rows = db.prepare("SELECT which FROM source_marker").all() as Array<{
            which: string;
        }>;
        expect(rows).toHaveLength(1);
        expect(rows[0].which).toBe("shared");
    });

    test("copies committed writes that are only in the legacy WAL", () => {
        const legacyDir = join(tmpRoot, "opencode", "storage", "plugin", "magic-context");
        mkdirSync(legacyDir, { recursive: true });
        const legacyDbPath = join(legacyDir, "context.db");

        const seed = new Database(legacyDbPath);
        seed.exec("PRAGMA journal_mode=WAL");
        seed.exec("CREATE TABLE x (id INTEGER)");
        // An older reader keeps every later write out of the main file, whatever
        // checkpoint the import causes.
        const reader = new Database(legacyDbPath);
        reader.exec("BEGIN");
        reader.prepare("SELECT COUNT(*) FROM x").get();
        seed.exec("INSERT INTO x VALUES (41)");
        expect(statSync(`${legacyDbPath}-wal`).size).toBeGreaterThan(0);

        try {
            const db = openDatabase();
            expect(db?.prepare("SELECT id FROM x").all()).toEqual([{ id: 41 }]);
        } finally {
            closeQuietly(reader);
            closeQuietly(seed);
        }
    });

    test("a failed copy creates no store, says how to go on, and is tried again", () => {
        const legacyDir = join(tmpRoot, "opencode", "storage", "plugin", "magic-context");
        const legacyDbPath = join(legacyDir, "context.db");
        const sharedDbPath = join(tmpRoot, "cortexkit", "magic-context", "context.db");
        // A folder in place of the file: it exists but can't be read as a store.
        mkdirSync(legacyDbPath, { recursive: true });

        let message = "";
        try {
            openDatabase();
        } catch (error) {
            message = (error as Error).message;
        }
        expect(message).toContain("storage unavailable");
        expect(message).toContain(legacyDbPath);
        expect(message).toContain("Nothing was lost");
        expect(message).toContain("tried again at the next start");
        expect(message).toContain(`move ${legacyDbPath} to another folder`);
        expect(existsSync(sharedDbPath)).toBe(false);

        // The next start finds the file readable again.
        closeDatabase();
        rmdirSync(legacyDbPath);
        const seed = new Database(legacyDbPath);
        seed.exec("CREATE TABLE marker (n INTEGER)");
        seed.exec("INSERT INTO marker VALUES (7)");
        closeQuietly(seed);
        expect(openDatabase()?.prepare("SELECT n FROM marker").all()).toEqual([{ n: 7 }]);
    });

    test("the async opener refuses a failed copy too, and moving the old file away starts fresh", async () => {
        const legacyDir = join(tmpRoot, "opencode", "storage", "plugin", "magic-context");
        const legacyDbPath = join(legacyDir, "context.db");
        const sharedDbPath = join(tmpRoot, "cortexkit", "magic-context", "context.db");
        mkdirSync(legacyDir, { recursive: true });
        writeFileSync(legacyDbPath, "this is not a database file at all".repeat(200));

        await expect(openDatabaseAsync()).rejects.toThrow("Nothing was lost");
        expect(existsSync(sharedDbPath)).toBe(false);

        renameSync(legacyDbPath, join(tmpRoot, "moved-away.db"));
        const db = await openDatabaseAsync();
        expect(db?.prepare("SELECT COUNT(*) AS n FROM memories").get()).toEqual({ n: 0 });
    });

    test("a caller that may not migrate leaves the copy to the boot opener", () => {
        const legacyDir = join(tmpRoot, "opencode", "storage", "plugin", "magic-context");
        const sharedDbPath = join(tmpRoot, "cortexkit", "magic-context", "context.db");
        mkdirSync(legacyDir, { recursive: true });
        const seed = new Database(join(legacyDir, "context.db"));
        seed.exec("CREATE TABLE marker (n INTEGER)");
        closeQuietly(seed);

        expect(openCurrentDatabase()).toBeNull();
        expect(existsSync(sharedDbPath)).toBe(false);
        expect(openDatabase()).not.toBeNull();
        expect(openCurrentDatabase()).not.toBeNull();
    });

    test("removes an interrupted run's copy even when the store is already in place", () => {
        const legacyDir = join(tmpRoot, "opencode", "storage", "plugin", "magic-context");
        const sharedDir = join(tmpRoot, "cortexkit", "magic-context");
        mkdirSync(legacyDir, { recursive: true });
        mkdirSync(sharedDir, { recursive: true });
        writeFileSync(join(legacyDir, "context.db"), "old");
        const seed = new Database(join(sharedDir, "context.db"));
        seed.exec("CREATE TABLE marker (n INTEGER)");
        closeQuietly(seed);
        const { pid } = spawnSync(process.execPath, ["-e", ""], { windowsHide: true });
        const leftover = join(sharedDir, `context.db.importing-${pid}.0123456789ab.tmp`);
        writeFileSync(leftover, "partial");

        expect(openDatabase()).not.toBeNull();
        expect(existsSync(leftover)).toBe(false);
    });

    test("copies embedding model cache subdirectory if present", () => {
        const legacyDir = join(tmpRoot, "opencode", "storage", "plugin", "magic-context");
        const legacyModelsDir = join(legacyDir, "models");
        mkdirSync(legacyModelsDir, { recursive: true });
        const legacyDbPath = join(legacyDir, "context.db");
        const seed = new Database(legacyDbPath);
        seed.run("CREATE TABLE x (id INTEGER)");
        closeQuietly(seed);
        writeFileSync(join(legacyModelsDir, "model-1.onnx"), "fake-onnx-bytes");
        mkdirSync(join(legacyModelsDir, "vocab"), { recursive: true });
        writeFileSync(join(legacyModelsDir, "vocab", "tokens.txt"), "vocab-data");

        openDatabase();

        const sharedModelsDir = join(tmpRoot, "cortexkit", "magic-context", "models");
        expect(existsSync(join(sharedModelsDir, "model-1.onnx"))).toBe(true);
        expect(readFileSync(join(sharedModelsDir, "model-1.onnx"), "utf8")).toBe("fake-onnx-bytes");
        expect(existsSync(join(sharedModelsDir, "vocab", "tokens.txt"))).toBe(true);
    });

    test.skipIf(process.platform === "win32")(
        "a model cache whose copy stops halfway does not appear at the shared location",
        () => {
            const legacyDir = join(tmpRoot, "opencode", "storage", "plugin", "magic-context");
            const legacyModelsDir = join(legacyDir, "models");
            mkdirSync(legacyModelsDir, { recursive: true });
            const seed = new Database(join(legacyDir, "context.db"));
            seed.run("CREATE TABLE x (id INTEGER)");
            closeQuietly(seed);
            writeFileSync(join(legacyModelsDir, "model-1.onnx"), "fake-onnx-bytes");
            // A socket can't be read as a file, also not by root. It gets its name in the
            // cache by a rename because the full path is too long to listen on.
            const listener = Bun.listen({ unix: join(tmpRoot, "s"), socket: { data() {} } });
            try {
                renameSync(join(tmpRoot, "s"), join(legacyModelsDir, "model-2.onnx"));
                expect(openDatabase()).not.toBeNull();
            } finally {
                listener.stop(true);
            }
            const names = readdirSync(join(tmpRoot, "cortexkit", "magic-context"));
            expect(names.filter((name) => name.startsWith("models"))).toEqual([]);
        },
    );

    test("migration is idempotent across multiple openDatabase calls", () => {
        const legacyDir = join(tmpRoot, "opencode", "storage", "plugin", "magic-context");
        mkdirSync(legacyDir, { recursive: true });
        const legacyDbPath = join(legacyDir, "context.db");
        const seed = new Database(legacyDbPath);
        seed.run("CREATE TABLE marker (n INTEGER)");
        seed.run("INSERT INTO marker VALUES (1)");
        closeQuietly(seed);

        // First open: migration happens.
        const db1 = openDatabase();
        const beforeWrite = db1.prepare("SELECT n FROM marker").get() as { n: number };
        expect(beforeWrite.n).toBe(1);

        // Add a row via the live DB to prove subsequent opens don't re-migrate
        // (which would clobber the new row).
        db1.run("INSERT INTO marker VALUES (2)");
        closeDatabase();

        // Second open: must reuse the migrated DB, NOT re-copy from legacy.
        const db2 = openDatabase();
        const rows = db2.prepare("SELECT n FROM marker ORDER BY n").all() as Array<{ n: number }>;
        expect(rows).toHaveLength(2);
        expect(rows[0].n).toBe(1);
        expect(rows[1].n).toBe(2);
    });
});
