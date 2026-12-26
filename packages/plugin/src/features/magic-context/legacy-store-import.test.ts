import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import {
    chmodSync,
    copyFileSync,
    existsSync,
    linkSync,
    lstatSync,
    mkdirSync,
    readdirSync,
    readFileSync,
    rmSync,
    symlinkSync,
    truncateSync,
    utimesSync,
    writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Database, isTransientSqliteError } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import { MAGIC_CONTEXT_STORAGE_ENTRIES } from "../../shared/storage-permissions";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";
import {
    importLegacyModelCache,
    importLegacyStore,
    type LegacyStoreImportSteps,
    removeAbandonedLegacyImports,
    resetFailedLegacyImports,
} from "./legacy-store-import";

describe("legacy store import", () => {
    let root: string;
    let targetDir: string;
    let legacy: string;
    let target: string;

    const snapshot: LegacyStoreImportSteps["writeSnapshot"] = (source, path) => {
        source.prepare("VACUUM INTO ?").run(path);
    };
    const steps = (overrides: Partial<LegacyStoreImportSteps>): LegacyStoreImportSteps => ({
        writeSnapshot: snapshot,
        link: linkSync,
        ...overrides,
    });
    const noHardLinks = () => {
        throw Object.assign(new Error("operation not supported"), { code: "ENOTSUP" });
    };
    const markers = (path: string): unknown[] => {
        const db = new Database(path, { readonly: true });
        try {
            return db.prepare("SELECT n FROM marker ORDER BY n").all();
        } finally {
            closeQuietly(db);
        }
    };

    beforeEach(() => {
        root = createTestTempDirFromPath(join(tmpdir(), "mc-legacy-import-"));
        targetDir = join(root, "shared");
        mkdirSync(targetDir);
        legacy = join(root, "old.db");
        target = join(targetDir, "context.db");
        const db = new Database(legacy);
        db.exec("CREATE TABLE marker (n INTEGER); CREATE TABLE other (n INTEGER)");
        db.exec("INSERT INTO marker VALUES (1), (2)");
        closeQuietly(db);
    });

    afterEach(() => {
        resetFailedLegacyImports();
        rmSync(root, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
    });

    test("the store appears under its final name only when it is complete, and nothing else stays", () => {
        let nameDuringCopy = "";
        importLegacyStore(
            legacy,
            target,
            0,
            steps({
                writeSnapshot: (source, path) => {
                    snapshot(source, path);
                    expect(existsSync(target)).toBe(false);
                    [nameDuringCopy = ""] = readdirSync(targetDir);
                    if (process.platform !== "win32") {
                        expect(lstatSync(path).mode & 0o777).toBe(0o600);
                    }
                },
            }),
        );
        expect(markers(target)).toEqual([{ n: 1 }, { n: 2 }]);
        expect(readdirSync(targetDir)).toEqual(["context.db"]);
        // A linked storage folder is made private only when every name in it is known.
        expect(
            MAGIC_CONTEXT_STORAGE_ENTRIES.some(
                (entry) => entry instanceof RegExp && entry.test(nameDuringCopy),
            ),
        ).toBe(true);
    });

    test("a copy that fails its check is not published", () => {
        expect(() =>
            importLegacyStore(
                legacy,
                target,
                0,
                steps({
                    writeSnapshot: (source, path) => {
                        source.exec(
                            "CREATE TABLE big (x TEXT); INSERT INTO big SELECT hex(randomblob(20000))",
                        );
                        snapshot(source, path);
                        // The table names in the first page stay readable.
                        const bytes = readFileSync(path);
                        bytes.fill(0xff, 4096 * 4, 4096 * 6);
                        writeFileSync(path, bytes);
                    },
                }),
            ),
        ).toThrow("the copy failed its check");
        expect(readdirSync(targetDir)).toEqual([]);
    });

    test("a copy that lacks a table is not published", () => {
        expect(() =>
            importLegacyStore(
                legacy,
                target,
                0,
                steps({
                    writeSnapshot: (source, path) => {
                        snapshot(source, path);
                        const copy = new Database(path);
                        copy.exec("DROP TABLE other");
                        closeQuietly(copy);
                    },
                }),
            ),
        ).toThrow("the copy lacks these tables: other");
        expect(readdirSync(targetDir)).toEqual([]);
    });

    test("SQLite's own unused bookkeeping table is not a missing table", () => {
        const db = new Database(legacy);
        db.exec("CREATE TABLE counted (id INTEGER PRIMARY KEY AUTOINCREMENT); DROP TABLE counted");
        closeQuietly(db);
        importLegacyStore(legacy, target, 0);
        expect(markers(target)).toHaveLength(2);
    });

    for (const [name, link] of [
        ["with hard links", linkSync],
        ["without hard links", noHardLinks],
    ] as const) {
        test(`a store that another process published first stays as it is, ${name}`, () => {
            importLegacyStore(
                legacy,
                target,
                0,
                steps({
                    link,
                    writeSnapshot: (source, path) => {
                        snapshot(source, path);
                        writeFileSync(target, "someone else's store");
                    },
                }),
            );
            expect(readFileSync(target, "utf8")).toBe("someone else's store");
            expect(readdirSync(targetDir)).toEqual(["context.db"]);
        });
    }

    test("publishes by rename on a file system without hard links", () => {
        importLegacyStore(legacy, target, 0, steps({ link: noHardLinks }));
        expect(markers(target)).toHaveLength(2);
        expect(readdirSync(targetDir)).toEqual(["context.db"]);
    });

    test.skipIf(process.platform === "win32")(
        "the rename does not replace a link whose target is missing",
        () => {
            symlinkSync(join(root, "not-mounted.db"), target);
            importLegacyStore(legacy, target, 0, steps({ link: noHardLinks }));
            expect(lstatSync(target).isSymbolicLink()).toBe(true);
        },
    );

    test("refuses a leftover log that SQLite would apply to the new store", () => {
        for (const suffix of ["-wal", "-journal"]) {
            writeFileSync(`${target}${suffix}`, "pages of another store");
            expect(() => importLegacyStore(legacy, target, 0)).toThrow(`${target}${suffix}`);
            expect(readFileSync(`${target}${suffix}`, "utf8")).toBe("pages of another store");
            expect(existsSync(target)).toBe(false);
            resetFailedLegacyImports();
            // An empty log holds no pages.
            truncateSync(`${target}${suffix}`);
        }
        importLegacyStore(legacy, target, 0);
        expect(markers(target)).toHaveLength(2);
    });

    test("an old file without tables leaves the way free for a new store", () => {
        rmSync(legacy);
        writeFileSync(legacy, "");
        importLegacyStore(legacy, target, 0);
        expect(readdirSync(targetDir)).toEqual([]);
    });

    test("a failed copy is not repeated in the same process", () => {
        let attempts = 0;
        const failing = steps({
            writeSnapshot: () => {
                attempts += 1;
                throw new Error("disk is full");
            },
        });
        expect(() => importLegacyStore(legacy, target, 0, failing)).toThrow("disk is full");
        expect(() => importLegacyStore(legacy, target, 0, failing)).toThrow("disk is full");
        expect(attempts).toBe(1);
        expect(readdirSync(targetDir)).toEqual([]);
    });

    test("a locked old store is reported as busy and can be copied as soon as it is free", () => {
        const owner = new Database(legacy);
        owner.exec("BEGIN EXCLUSIVE");
        let failure: unknown;
        try {
            importLegacyStore(legacy, target, 0);
        } catch (error) {
            failure = error;
        } finally {
            closeQuietly(owner);
        }
        expect(isTransientSqliteError(failure)).toBe(true);
        expect(existsSync(target)).toBe(false);
        importLegacyStore(legacy, target, 0);
        expect(markers(target)).toHaveLength(2);
    });

    describe.skipIf(process.platform === "win32")("an old store in WAL mode", () => {
        /** The main file alone, which is still in WAL mode, as a finished program leaves it. */
        const leaveMainFileOnly = (dir: string): string => {
            const db = new Database(legacy);
            db.exec("PRAGMA journal_mode=WAL");
            db.exec("INSERT INTO marker VALUES (3)");
            db.exec("PRAGMA wal_checkpoint(TRUNCATE)");
            closeQuietly(db);
            mkdirSync(dir);
            const path = join(dir, "context.db");
            copyFileSync(legacy, path);
            return path;
        };

        test("is copied when SQLite can't create its companion files, unless a log holds data", () => {
            const old = leaveMainFileOnly(join(root, "old"));
            // Also root can't create a file in a folder that isn't there.
            symlinkSync(join(root, "missing", "shm"), `${old}-shm`);
            const ordinary = new Database(old);
            expect(() => ordinary.prepare("SELECT n FROM marker").all()).toThrow();
            closeQuietly(ordinary);

            writeFileSync(`${old}-wal`, "pages that aren't in the main file");
            expect(() => importLegacyStore(old, target, 0)).toThrow("could not be copied");
            expect(readdirSync(targetDir)).toEqual([]);

            resetFailedLegacyImports();
            rmSync(`${old}-wal`);
            importLegacyStore(old, target, 0);
            expect(markers(target)).toEqual([{ n: 1 }, { n: 2 }, { n: 3 }]);
        });

        // Root may write everywhere.
        test.skipIf(process.getuid?.() === 0)(
            "is copied out of a read-only folder, unless a rollback journal holds data",
            () => {
                const dir = join(root, "old");
                const old = leaveMainFileOnly(dir);
                const journal = `${old}-journal`;
                writeFileSync(journal, "pages to roll back", { mode: 0o400 });
                chmodSync(dir, 0o500);
                try {
                    expect(() => importLegacyStore(old, target, 0)).toThrow("could not be copied");
                    expect(readdirSync(targetDir)).toEqual([]);
                    expect(existsSync(journal)).toBe(true);

                    resetFailedLegacyImports();
                    chmodSync(dir, 0o700);
                    rmSync(journal);
                    chmodSync(dir, 0o500);
                    importLegacyStore(old, target, 0);
                    expect(markers(target)).toEqual([{ n: 1 }, { n: 2 }, { n: 3 }]);
                } finally {
                    chmodSync(dir, 0o700);
                }
            },
        );
    });

    test("removes only temporary copies whose owner is gone", () => {
        const { pid: deadPid } = spawnSync(process.execPath, ["-e", ""], { windowsHide: true });
        const temp = (pid: number, suffix = "") =>
            join(targetDir, `context.db.importing-${pid}.0123456789ab.tmp${suffix}`);
        const dead = [temp(deadPid), temp(deadPid, "-journal")];
        const live = temp(process.pid);
        const models = (pid: number) => {
            const path = join(targetDir, `models.importing-${pid}.0123456789ab.tmp`);
            mkdirSync(join(path, "onnx"), { recursive: true });
            writeFileSync(join(path, "onnx", "model.onnx"), "partial");
            return path;
        };
        const deadModels = models(deadPid);
        const liveModels = models(process.pid);
        const unrelated = join(targetDir, "context.db.importing-notes.txt");
        for (const path of [...dead, live, unrelated]) writeFileSync(path, "x");

        removeAbandonedLegacyImports(targetDir);
        expect([...dead, deadModels].filter((path) => existsSync(path))).toEqual([]);
        expect(existsSync(live)).toBe(true);
        expect(existsSync(join(liveModels, "onnx", "model.onnx"))).toBe(true);
        expect(existsSync(unrelated)).toBe(true);

        // Last written long before this process started: the number was used again.
        utimesSync(live, new Date(0), new Date(0));
        removeAbandonedLegacyImports(targetDir);
        expect(existsSync(live)).toBe(false);
        expect(existsSync(unrelated)).toBe(true);
    });

    test("a model cache that is there already stays as it is, and no temporary folder is left", () => {
        const oldModels = join(root, "models");
        const models = join(targetDir, "models");
        for (const [folder, content] of [
            [oldModels, "old"],
            [models, "new"],
        ] as const) {
            mkdirSync(folder);
            writeFileSync(join(folder, "model.onnx"), content);
        }
        importLegacyModelCache(oldModels, models);
        expect(readFileSync(join(models, "model.onnx"), "utf8")).toBe("new");

        rmSync(models, { recursive: true });
        importLegacyModelCache(oldModels, models);
        expect(readFileSync(join(models, "model.onnx"), "utf8")).toBe("old");
        expect(readdirSync(targetDir)).toEqual(["models"]);
    });

    test("works on Node's SQLite too", async () => {
        const built = await Bun.build({
            entrypoints: [join(import.meta.dir, "legacy-store-import.ts")],
            outdir: join(root, "node"),
            naming: "[name].mjs",
            target: "node",
            format: "esm",
        });
        expect(built.success).toBe(true);
        const script = `
            const { importLegacyStore } = await import(process.argv[1]);
            importLegacyStore(process.argv[2], process.argv[3], 0);
        `;
        const child = spawnSync(
            "node",
            [
                "--input-type=module",
                "-e",
                script,
                `file://${join(root, "node", "legacy-store-import.mjs")}`,
                legacy,
                target,
            ],
            { encoding: "utf8", windowsHide: true },
        );
        expect(child.stderr).not.toContain("Error");
        expect(child.status).toBe(0);
        expect(markers(target)).toHaveLength(2);
        expect(readdirSync(targetDir)).toEqual(["context.db"]);
    });
});
