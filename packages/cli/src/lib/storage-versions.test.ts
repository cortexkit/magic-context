/// <reference types="bun-types" />

import { describe, expect, it } from "bun:test";
import type { execFileSync } from "node:child_process";
import { rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
    FORK_MIGRATION_VERSION_FLOOR,
    initializeDatabase,
    LATEST_SUPPORTED_VERSION,
    runMigrations,
} from "@magic-context/core/features/magic-context/storage";
import {
    __resetRpcIdentityTestHooks,
    __setRpcIdentityTestHooks,
} from "@magic-context/core/shared/rpc-utils";
import { Database } from "@magic-context/core/shared/sqlite";
import { createTestTempDirFromPath } from "../../../plugin/src/shared/test-temp-dir";
import {
    checkLiveStorageVersionFence,
    checkStorageVersionFence,
    formatStorageVersions,
    readStorageVersions,
    STALE_BUILD_RESTART_INSTRUCTION,
} from "./storage-versions";

describe("storage versions probe", () => {
    it("reads the live upstream migration lane and binary fence from a fully migrated DB", () => {
        const db = new Database(":memory:");
        try {
            initializeDatabase(db);
            runMigrations(db);

            const versions = readStorageVersions(db);

            // A fully migrated DB sits exactly at the fence: the upstream-lane query
            // and the compile-time constant must agree, and the probe reports both.
            expect(versions.context_db_schema_version).toBe(LATEST_SUPPORTED_VERSION);
            expect(versions.plugin_supported_version).toBe(LATEST_SUPPORTED_VERSION);
            expect(formatStorageVersions(versions)).toBe(
                `Storage versions: context_db_schema_version=${LATEST_SUPPORTED_VERSION}, ` +
                    `plugin_supported_version=${LATEST_SUPPORTED_VERSION}`,
            );
        } finally {
            db.close();
        }
    });

    it("follows an older live DB version while the fence stays put", () => {
        const db = new Database(":memory:");
        try {
            // A DB last touched by an older binary: the upstream lane stops at 50.
            db.exec("CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY)");
            db.prepare("INSERT INTO schema_migrations (version) VALUES (?)").run(50);

            const versions = readStorageVersions(db);

            expect(versions.context_db_schema_version).toBe(50);
            expect(versions.plugin_supported_version).toBe(LATEST_SUPPORTED_VERSION);
            expect(formatStorageVersions(versions)).toBe(
                "Storage versions: context_db_schema_version=50, " +
                    `plugin_supported_version=${LATEST_SUPPORTED_VERSION}`,
            );
        } finally {
            db.close();
        }
    });

    it("ignores fork rows when reporting the upstream lane", () => {
        const db = new Database(":memory:");
        try {
            initializeDatabase(db);
            runMigrations(db);
            db.prepare(
                "INSERT INTO schema_migrations(version, description, applied_at) VALUES (?, ?, ?), (?, ?, ?)",
            ).run(
                FORK_MIGRATION_VERSION_FLOOR,
                "fork migration 10000",
                0,
                FORK_MIGRATION_VERSION_FLOOR + 1,
                "fork migration 10001",
                0,
            );

            const versions = readStorageVersions(db);

            expect(versions.context_db_schema_version).toBe(LATEST_SUPPORTED_VERSION);
            expect(versions.plugin_supported_version).toBe(LATEST_SUPPORTED_VERSION);
        } finally {
            db.close();
        }
    });

    it("reports 0 for a DB without a migrations table", () => {
        const db = new Database(":memory:");
        try {
            const versions = readStorageVersions(db);
            expect(versions.context_db_schema_version).toBe(0);
            expect(versions.plugin_supported_version).toBe(LATEST_SUPPORTED_VERSION);
        } finally {
            db.close();
        }
    });
});

describe("checkStorageVersionFence", () => {
    it("alarms only when the database is newer than the build", () => {
        const result = checkStorageVersionFence({
            context_db_schema_version: 73,
            plugin_supported_version: 72,
        });

        expect(result.alarm).toBe(true);
        expect(result.message).toContain(STALE_BUILD_RESTART_INSTRUCTION);
    });

    it("reports migrations pending without alarming when the database is older", () => {
        const result = checkStorageVersionFence({
            context_db_schema_version: 71,
            plugin_supported_version: 72,
        });
        expect(result).toEqual({
            alarm: false,
            message:
                "Upstream migrations pending: context.db is v71; this build supports through v72.",
        });
    });

    it("prints the actionable migration guard when live OpenCode servers block it", () => {
        const result = checkStorageVersionFence(
            {
                context_db_schema_version: 73,
                plugin_supported_version: 74,
            },
            {
                blockingProcesses: [
                    { harness: "OpenCode server", pid: 5736 },
                    { harness: "OpenCode server", pid: 5736 },
                ],
            },
        );

        expect(result.alarm).toBe(true);
        expect(result.message).toContain("OpenCode server (PID 5736)");
        expect(result.message).toContain("an older Magic Context build");
        expect(result.message).toContain("shut it down and retry");
        // Doctor states both versions and the fix for a host that loads an older build.
        expect(result.message).toContain(
            "The database is at upstream migration v73; this build needs v74.",
        );
        expect(result.message).toContain(
            "stop it or update its Magic Context build, then start this host once",
        );
    });
});

describe("doctor's fence check follows the runtime's classification of the store", () => {
    const blocker = [{ kind: "Pi" as const, pid: 41001 }];

    it("reports a store that holds no tables as new, without reading processes or naming a blocked upgrade", () => {
        let probed = 0;
        const result = checkStorageVersionFence(
            { context_db_schema_version: 0, plugin_supported_version: 74 },
            {
                blockingProcesses: () => {
                    probed++;
                    return blocker;
                },
                storeHoldsNoTables: true,
            },
        );

        expect(result).toEqual({
            alarm: false,
            message:
                "New store: context.db holds no tables yet; this build creates it at v74 on first start.",
        });
        expect(probed).toBe(0);
    });

    for (const version of [0, 1]) {
        it(`still reads processes and reports the blocked upgrade for a used store at v${version}`, () => {
            let probed = 0;
            const result = checkStorageVersionFence(
                { context_db_schema_version: version, plugin_supported_version: 74 },
                {
                    blockingProcesses: () => {
                        probed++;
                        return blocker;
                    },
                },
            );

            expect(probed).toBe(1);
            expect(result.alarm).toBe(true);
            expect(result.message).toContain("Pi (PID 41001)");
            expect(result.message).toContain(
                `The database is at upstream migration v${version}; this build needs v74.`,
            );
        });
    }

    const LEDGER_SQL =
        "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, description TEXT NOT NULL, applied_at INTEGER NOT NULL)";
    const FORK_ROW_SQL = "INSERT INTO schema_migrations VALUES (10000, 'downstream migration', 1)";

    /** A complete store at this build's version, then `sql` applied to it. */
    function completeStore(db: Database, sql: string): void {
        initializeDatabase(db);
        runMigrations(db);
        db.exec(sql);
    }

    // The Pi and OpenCode doctors both call checkLiveStorageVersionFence, so
    // these cases cover each doctor's classification and live-process read.
    const stores = [
        { name: "an empty file", seed: (_db: Database) => {}, alarm: false },
        {
            name: "a file holding only an empty migration ledger",
            seed: (db: Database) => db.exec(LEDGER_SQL),
            alarm: false,
        },
        {
            name: "a store written before the migration ledger existed",
            seed: (db: Database) =>
                db.exec(
                    "CREATE TABLE session_notes (id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, content TEXT NOT NULL, created_at INTEGER NOT NULL); INSERT INTO session_notes(session_id, content, created_at) VALUES ('legacy-session', 'keep', 1)",
                ),
            alarm: true,
        },
        {
            name: "a store with tables whose ledger holds only a fork's row",
            seed: (db: Database) =>
                completeStore(db, `DELETE FROM schema_migrations; ${FORK_ROW_SQL}`),
            alarm: true,
        },
        {
            name: "a store holding only a ledger with a fork's row",
            seed: (db: Database) => db.exec(`${LEDGER_SQL}; ${FORK_ROW_SQL}`),
            alarm: true,
        },
        {
            name: "a store with tables and an emptied ledger",
            seed: (db: Database) => completeStore(db, "DELETE FROM schema_migrations"),
            alarm: true,
        },
        {
            name: "a store with tables whose ledger was dropped",
            seed: (db: Database) => completeStore(db, "DROP TABLE schema_migrations"),
            alarm: true,
        },
    ] as const;

    for (const store of stores) {
        it(`#given a confirmed Pi process and ${store.name} #then the doctors ${store.alarm ? "report" : "do not report"} a blocked upgrade`, () => {
            const storageDir = createTestTempDirFromPath(join(tmpdir(), "mc-doctor-fence-"));
            const db = new Database(":memory:");
            let probed = 0;
            __setRpcIdentityTestHooks({
                processListExecFileSync: (() => {
                    probed++;
                    return " 41001 node /opt/node_modules/@mariozechner/pi-coding-agent/dist/cli.js\n";
                }) as typeof execFileSync,
            });
            try {
                store.seed(db);
                const versions = readStorageVersions(db);
                expect(versions.context_db_schema_version).toBe(0);

                const result = checkLiveStorageVersionFence(db, versions, storageDir);

                expect(result.alarm).toBe(store.alarm);
                if (store.alarm) {
                    expect(probed).toBeGreaterThan(0);
                    expect(result.message).toContain("Pi (PID 41001)");
                    expect(result.message).toContain(
                        `The database is at upstream migration v0; this build needs v${LATEST_SUPPORTED_VERSION}.`,
                    );
                } else {
                    expect(probed).toBe(0);
                    expect(result.message).toStartWith("New store:");
                }
            } finally {
                db.close();
                __resetRpcIdentityTestHooks();
                rmSync(storageDir, { recursive: true, force: true });
            }
        });
    }

    it("#given a confirmed Pi process and a used store one version below this build #then the doctors report a blocked upgrade", () => {
        const storageDir = createTestTempDirFromPath(join(tmpdir(), "mc-doctor-fence-"));
        const db = new Database(":memory:");
        __setRpcIdentityTestHooks({
            processListExecFileSync: (() =>
                " 41001 node /opt/node_modules/@mariozechner/pi-coding-agent/dist/cli.js\n") as typeof execFileSync,
        });
        try {
            completeStore(
                db,
                `DELETE FROM schema_migrations WHERE version = ${LATEST_SUPPORTED_VERSION}`,
            );
            const versions = readStorageVersions(db);
            expect(versions.context_db_schema_version).toBe(LATEST_SUPPORTED_VERSION - 1);

            const result = checkLiveStorageVersionFence(db, versions, storageDir);

            expect(result.alarm).toBe(true);
            expect(result.message).toContain("Pi (PID 41001)");
        } finally {
            db.close();
            __resetRpcIdentityTestHooks();
            rmSync(storageDir, { recursive: true, force: true });
        }
    });
});
