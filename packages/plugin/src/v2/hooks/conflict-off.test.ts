/**
 * OpenCode 2 setup in a project that also configures another context manager.
 * Magic Context turns itself off there: it registers no hook, so the host and
 * the other plugin serve every turn untouched, and it says why on the console
 * and in its log, because Desktop and API clients have no other place to see it.
 */
import { afterEach, expect, spyOn, test } from "bun:test";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import * as logger from "../../shared/logger";
import { createTestTempDir } from "../../shared/test-temp-dir";
import { registerContext } from "./context";
import type { V2Context } from "./types";

const LINE =
    "[magic-context] v2 setup disabled by conflicting context hooks: opencode-dcp plugin is installed — it conflicts with Magic Context's context management";

const cleanups: (() => void)[] = [];
afterEach(() => {
    for (const cleanup of cleanups.splice(0)) cleanup();
});

function conflictedHost() {
    const { dir, cleanup } = createTestTempDir("mc-conflict-", "oc2-setup-");
    cleanups.push(cleanup);
    writeFileSync(
        join(dir, "opencode.json"),
        JSON.stringify({ plugin: ["@tarquinen/opencode-dcp"] }),
    );
    const calls: string[] = [];
    const record =
        (name: string) =>
        async (...args: unknown[]) => {
            calls.push(typeof args[0] === "string" ? `${name}:${args[0]}` : name);
        };
    const host = {
        location: { directory: dir },
        session: {
            remove: record("remove"),
            compact: record("compact"),
            hook: record("hook"),
            synthetic: record("synthetic"),
            prompt: record("prompt"),
        },
        command: { transform: record("command.transform"), reload: record("command.reload") },
        storage: { get: record("storage.get"), set: record("storage.set") },
        event: { subscribe: () => ({ [Symbol.asyncIterator]: async function* () {} }) },
    } as unknown as V2Context;
    return { host, calls };
}

test("a conflict registers nothing with the host, so no turn is refused or shaped", async () => {
    const { host, calls } = conflictedHost();
    const warn = spyOn(console, "warn").mockImplementation(() => {});
    try {
        expect(await registerContext(host)).toBeUndefined();
        // No context, compaction or generate hook, no command, no synthetic
        // message: nothing through which Magic Context could touch a turn.
        expect(calls).toEqual([]);
    } finally {
        warn.mockRestore();
    }
});

test("a conflict is reported on the console and in the plugin log with every reason", async () => {
    const { host } = conflictedHost();
    const warnings: unknown[] = [];
    const messages: string[] = [];
    const warn = spyOn(console, "warn").mockImplementation((message) => {
        warnings.push(message);
    });
    const log = spyOn(logger, "log").mockImplementation((message) => {
        messages.push(message);
    });
    try {
        await registerContext(host);
        expect(warnings).toEqual([LINE]);
        expect(messages).toContain(LINE);
    } finally {
        warn.mockRestore();
        log.mockRestore();
    }
});
