import { expect, test } from "bun:test";
import { utimesSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { createTestTempDir } from "@magic-context/core/shared/test-temp-dir";
import { checkHostSqliteRuntimes, type HostSqliteLogSource } from "./host-sqlite-runtime";

const OLD = "2026-11-28T00:00:00.000Z";
const NEW = "2026-11-29T00:00:00.000Z";

function fact(harness: HostSqliteLogSource["harness"], version: string, time = NEW): string {
    return `[${time}] [magic-context][global] host SQLite runtime harness=${harness} sqlite=${version} runtime=Bun version=1.3.6 binding=bun:sqlite\n`;
}

function fixture(harness: HostSqliteLogSource["harness"], body: string, deployed = OLD) {
    const dir = createTestTempDir("mc-doctor-sqlite-");
    const binaryPath = join(dir.dir, "host");
    const log = join(dir.dir, "host.log");
    writeFileSync(binaryPath, "fake host; not executable");
    utimesSync(binaryPath, new Date(deployed), new Date(deployed));
    writeFileSync(log, body);
    return {
        check: { harness, binaryPath, files: [{ path: log, exists: true }] },
        close: () => dir.cleanup(),
    };
}

test("doctor warns for the affected host but not the fixed host in the same check", () => {
    const allLogs = fact("opencode", "3.51.2") + fact("opencode2", "3.51.3");
    const a = fixture("opencode", allLogs);
    const b = fixture("opencode2", allLogs);
    try {
        expect(checkHostSqliteRuntimes([a.check, b.check])).toEqual([
            {
                status: "warn",
                message:
                    "OpenCode 1 uses SQLite 3.51.2, which can corrupt a database with concurrent WAL writers; update OpenCode 1 or its runtime to get SQLite 3.51.3 or later.",
            },
        ]);
    } finally {
        a.close();
        b.close();
    }
});

test("doctor does not use a stale, missing, or unparseable host SQLite fact", () => {
    const stale = fixture("opencode", fact("opencode", "3.51.2", OLD), NEW);
    const missing = fixture("pi", "");
    const malformed = fixture("omp", fact("omp", "3.51.2", OLD) + fact("omp", "bad"));
    try {
        expect(checkHostSqliteRuntimes([stale.check, missing.check, malformed.check])).toEqual([
            {
                status: "info",
                message: "SQLite version of OpenCode 1 not known yet; start it once",
            },
            { status: "info", message: "SQLite version of Pi not known yet; start it once" },
            { status: "info", message: "SQLite version of Oh My Pi not known yet; start it once" },
        ]);
    } finally {
        stale.close();
        missing.close();
        malformed.close();
    }
});

test("doctor warns only within the WAL-reset range and excludes both fixed backport lines", () => {
    for (const [version, affected] of [
        ["3.6.23", false],
        ["3.7.0", true],
        ["3.44.5", true],
        ["3.44.6", false],
        ["3.44.7", false],
        ["3.45.0", true],
        ["3.50.6", true],
        ["3.50.7", false],
        ["3.50.8", false],
        ["3.51.2", true],
        ["3.51.3", false],
    ] as const) {
        const host = fixture("opencode", fact("opencode", version));
        try {
            const results = checkHostSqliteRuntimes([host.check]);
            expect(results, `SQLite ${version}`).toEqual(
                affected ? [expect.objectContaining({ status: "warn" })] : [],
            );
        } finally {
            host.close();
        }
    }
});
