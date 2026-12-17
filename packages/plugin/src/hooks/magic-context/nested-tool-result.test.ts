/// <reference types="bun-types" />

import { describe, expect, test } from "bun:test";

import { runMigrations } from "../../features/magic-context/migrations";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import { Database } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import { CHANNEL1_SENTINEL, type Channel1State } from "./ctx-reduce-nudge";
import { createToolExecuteAfterHook } from "./hook-handlers";

// Issue 1147: a tool a script calls (OpenCode 1 and 2 Code Mode) returns its
// result to the script, not the model. The ctx_reduce reminder must neither be
// appended to such a result nor count it, so the reminder lands on the next
// result the model sees.

function createTestDb(): Database {
    const db = new Database(":memory:");
    initializeDatabase(db);
    runMigrations(db);
    return db;
}

/** A measured tail whose reclaimable share fires the in-turn reminder. */
function firingState(): Channel1State {
    return {
        baselineU: 150_000,
        baselineT: 180_000,
        turnDeltaU: 0,
        turnDeltaT: 0,
        usableWindow: 128_000,
        realUserTurnCount: 1,
        baselineGeneration: 1,
        computedAt: 1,
        evaluable: true,
        generationInvalidated: false,
        baselineParts: [],
        contentSignature: "issue-1147",
        reducedSinceRefresh: false,
        oldestReclaimableToolTags: [],
    } as Channel1State;
}

function setup(sessionID: string) {
    const db = createTestDb();
    const states = new Map<string, Channel1State>([[sessionID, firingState()]]);
    const hook = createToolExecuteAfterHook({ db, channel1StateBySession: states });
    return { db, states, hook };
}

describe("issue 1147: OpenCode tool results a script receives", () => {
    test("control: a model-facing string result gets the reminder", async () => {
        const { db, hook } = setup("ses-control");
        try {
            const output = { output: "fresh result" };
            await hook({ tool: "bash", sessionID: "ses-control", callID: "toolu_1" }, output);
            expect(output.output).toContain(CHANNEL1_SENTINEL);
        } finally {
            closeQuietly(db);
        }
    });

    test("OpenCode 2: a result marked nested stays identical, is not measured, and the next outer result is reminded", async () => {
        const { db, states, hook } = setup("ses-nested");
        try {
            const output = { output: '{"count":0,"status":"ok"}' };
            await hook({ tool: "lookup", sessionID: "ses-nested", nested: true }, output);
            expect(output.output).toBe('{"count":0,"status":"ok"}');
            expect(states.get("ses-nested")?.turnDeltaT).toBe(0);

            const outer = { output: "script finished" };
            await hook({ tool: "execute", sessionID: "ses-nested" }, outer);
            expect(outer.output).toContain(CHANNEL1_SENTINEL);
        } finally {
            closeQuietly(db);
        }
    });

    test("OpenCode 1: a Code Mode child call's MCP result (no string output) is left alone and not measured", async () => {
        // OpenCode 1's code-mode.ts passes the MCP CallToolResult of each child
        // call to tool.execute.after under the id `<outer call>/<n>`; it has no
        // string `output`, which the reminder needs.
        const { db, states, hook } = setup("ses-oc1");
        try {
            const result = {
                content: [{ type: "text", text: '{"count":0,"status":"ok"}' }],
                structuredContent: { count: 0, status: "ok" },
            };
            const original = JSON.stringify(result);
            await hook(
                { tool: "github_search", sessionID: "ses-oc1", callID: "toolu_outer/1" },
                result,
            );
            expect(JSON.stringify(result)).toBe(original);
            expect(states.get("ses-oc1")?.turnDeltaT).toBe(0);
        } finally {
            closeQuietly(db);
        }
    });
});
