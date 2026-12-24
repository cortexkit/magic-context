import { describe, expect, test } from "bun:test";
import { rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { isUniqueConstraintError } from "./sqlite";
import { createTestTempDirFromPath } from "./test-temp-dir";
import { runUniqueConstraintRaces } from "./unique-constraint-race-test-support";

const raceResult = {
    tags: [
        { id: "other:p0", n: 1 },
        { id: "own:p0", n: 2 },
    ],
    returned: { otherTag: 1, ownTag: 2 },
    memory: { sameRow: true, inserted: false, seenCount: 2 },
};

const node = Bun.which("node");

describe("a write that loses a race for a UNIQUE key", () => {
    test("takes the next tag number and reuses the other writer's memory (Bun)", () => {
        const directory = createTestTempDirFromPath(join(tmpdir(), "unique-race-bun-"));
        try {
            expect(runUniqueConstraintRaces(directory)).toMatchObject(raceResult);
        } finally {
            rmSync(directory, { recursive: true, force: true });
        }
    });

    test.skipIf(!node)(
        `takes the next tag number and reuses the other writer's memory (Node${node ? "" : ": skipped, no node on PATH"})`,
        async () => {
            const directory = createTestTempDirFromPath(join(tmpdir(), "unique-race-node-"));
            try {
                const entry = join(directory, "entry.ts");
                const support = new URL("./unique-constraint-race-test-support.ts", import.meta.url)
                    .pathname;
                writeFileSync(
                    entry,
                    `import { runUniqueConstraintRaces } from ${JSON.stringify(support)};
console.log(JSON.stringify(runUniqueConstraintRaces(${JSON.stringify(directory)})));`,
                );
                const built = await Bun.build({
                    entrypoints: [entry],
                    outdir: directory,
                    target: "node",
                    format: "esm",
                    splitting: true,
                    external: ["node:sqlite", "bun:sqlite"],
                });
                expect(built.success).toBe(true);
                const child = Bun.spawn([node as string, join(directory, "entry.js")], {
                    stdout: "pipe",
                    stderr: "pipe",
                    windowsHide: true,
                });
                const [stdout, stderr, exit] = await Promise.all([
                    new Response(child.stdout).text(),
                    new Response(child.stderr).text(),
                    child.exited,
                ]);
                expect(exit, stderr).toBe(0);
                expect(JSON.parse(stdout.trim().split("\n").at(-1) ?? "")).toMatchObject(
                    raceResult,
                );
            } finally {
                rmSync(directory, { recursive: true, force: true });
            }
        },
        30_000,
    );
});

test("a UNIQUE conflict is recognised in both SQLite adapters' forms, a PRIMARY KEY conflict in neither", () => {
    expect(isUniqueConstraintError({ code: "SQLITE_CONSTRAINT_UNIQUE" })).toBe(true);
    expect(isUniqueConstraintError({ code: "ERR_SQLITE_ERROR", errcode: 2067 })).toBe(true);
    expect(isUniqueConstraintError({ code: "SQLITE_CONSTRAINT_PRIMARYKEY" })).toBe(false);
    expect(isUniqueConstraintError({ code: "ERR_SQLITE_ERROR", errcode: 1555 })).toBe(false);
    expect(isUniqueConstraintError({ code: "ERR_SQLITE_ERROR", errcode: 19 })).toBe(false);
    expect(isUniqueConstraintError(undefined)).toBe(false);
});
