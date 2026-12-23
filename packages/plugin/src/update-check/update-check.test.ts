import { afterEach, beforeEach, describe, expect, spyOn, test } from "bun:test";
import { mkdirSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import * as logger from "../shared/logger";
import {
    createSandbox,
    NAME,
    NEWER,
    RUNNING,
    read,
    type Sandbox,
    setEnv,
    startRegistry,
    type TestRegistry,
    waitFor,
} from "./__tests__/sandbox";
import { runUpdateCheck, startUpdateCheck } from "./index";

const HOUR = 60 * 60 * 1000;

const startToast = {
    title: `Magic Context ${RUNNING}`,
    message: "Magic Context is active.",
    variant: "info",
    duration: 3000,
};
const pinnedToast = (version: string) => ({
    title: `Magic Context ${version}`,
    message: `v${version} available. This version was pinned by you; update your OpenCode plugin config to upgrade.`,
    variant: "info",
    duration: 8000,
});
const successToast = {
    title: "Magic Context Update Ready",
    message: `v${RUNNING} → v${NEWER}\nRestart OpenCode to apply.`,
    variant: "success",
    duration: 8000,
};
const errorToast = {
    title: `Magic Context ${NEWER}`,
    message: `v${NEWER} available, but auto-update failed to update both plugin configs.`,
    variant: "error",
    duration: 8000,
};
const warningToast = {
    title: "Magic Context update check failed",
    message:
        "Could not check npm for @cortexkit/opencode-magic-context updates. Continuing with the cached version.",
    variant: "warning",
    duration: 8000,
};

let sandbox: Sandbox;
let restoreEnv: () => void;
let registry: TestRegistry;
let log: ReturnType<typeof spyOn<typeof logger, "log">>;
let toasts: unknown[];
let statePath: string;

beforeEach(() => {
    sandbox = createSandbox({ withOpenCode: false });
    restoreEnv = setEnv(sandbox.env);
    log = spyOn(logger, "log").mockImplementation(() => {});
    toasts = [];
    statePath = join(sandbox.storageDir, "last-update-check.json");
    useRegistry({ latest: NEWER });
});

afterEach(() => {
    registry.stop();
    log.mockRestore();
    restoreEnv();
    sandbox.cleanup();
});

function useRegistry(answer: Parameters<typeof startRegistry>[0]): void {
    registry?.stop();
    registry = startRegistry(answer);
    process.env.npm_config_registry = registry.url;
}

const host = () => ({
    directory: sandbox.project,
    client: {
        tui: {
            showToast: ({ body }: { body: unknown }) => {
                toasts.push(body);
                return Promise.reject(new Error("no terminal"));
            },
        },
    },
});

const check = (signal = new AbortController().signal, client: unknown = host().client) =>
    runUpdateCheck({ ...host(), client }, { storageDir: sandbox.storageDir, signal });

/** Entries in the project's server and TUI file. Undefined: no such file. */
function entries(server?: string, tui?: string): void {
    if (server) sandbox.settings(join(sandbox.project, "opencode.json"), [server]);
    if (tui) sandbox.settings(join(sandbox.project, "tui.json"), [tui]);
}

const entryIn = (name: string) => JSON.parse(read(join(sandbox.project, name))).plugin[0] as string;

function writeState(state: Record<string, unknown> | string): void {
    mkdirSync(dirname(statePath), { recursive: true });
    writeFileSync(statePath, typeof state === "string" ? state : JSON.stringify(state));
}

const readState = () => JSON.parse(read(statePath));
const logLines = () => log.mock.calls.map(([message]) => String(message));

function expectUnchanged(server: string, tui?: string): void {
    expect(entryIn("opencode.json")).toBe(server);
    if (tui) expect(entryIn("tui.json")).toBe(tui);
}

describe("an update", () => {
    test("writes the new version on both sides, notes the pin and tells the user", async () => {
        entries(NAME, NAME);
        const before = Date.now();
        await check();
        expectUnchanged(`${NAME}@${NEWER}`, `${NAME}@${NEWER}`);
        expect(toasts).toEqual([startToast, successToast]);
        const state = readState();
        expect(state).toEqual({
            lastCheckedMs: expect.any(Number),
            updaterPinnedSpec: `${NAME}@${NEWER}`,
            updaterPinnedAt: expect.any(Number),
        });
        expect(state.lastCheckedMs).toBeGreaterThanOrEqual(before);
        expect(state.updaterPinnedAt).toBeGreaterThanOrEqual(before);
    });

    test("goes on from the entry that the updater wrote itself", async () => {
        entries(`${NAME}@0.49.1`, NAME);
        writeState({ updaterPinnedSpec: `${NAME}@0.49.1`, updaterPinnedAt: 1 });
        await check();
        expectUnchanged(`${NAME}@${NEWER}`, `${NAME}@${NEWER}`);
        expect(logLines()).toContain(
            "[auto-update-checker] Version was pinned by the updater; continuing auto-update",
        );
    });

    test("without a TUI entry changes only the server side", async () => {
        entries(NAME);
        await check();
        expectUnchanged(`${NAME}@${NEWER}`);
        expect(toasts).toEqual([startToast, successToast]);
    });

    test("with one side already at the new version changes only the other one", async () => {
        entries(NAME, `${NAME}@${NEWER}`);
        writeState({ updaterPinnedSpec: `${NAME}@${NEWER}`, updaterPinnedAt: 1 });
        await check();
        expectUnchanged(`${NAME}@${NEWER}`, `${NAME}@${NEWER}`);
        expect(toasts).toEqual([startToast, successToast]);
    });

    test("that fails tells the user, and does not note a pin", async () => {
        entries(NAME);
        const escaped = `{"plugin": ["${NAME.replace("@", "\\u0040")}"]}`;
        sandbox.settings(join(sandbox.project, "tui.json"), escaped);
        await check();
        expectUnchanged(NAME);
        expect(toasts).toEqual([startToast, errorToast]);
        expect(readState()).toEqual({ lastCheckedMs: expect.any(Number) });
    });

    test("does not depend on a client that can show messages", async () => {
        for (const client of [
            {},
            { tui: {} },
            null,
            {
                tui: {
                    showToast: () => {
                        throw 1;
                    },
                },
            },
        ]) {
            entries(NAME);
            writeState({});
            await check(undefined, client);
            expectUnchanged(`${NAME}@${NEWER}`);
        }
    });
});

describe("the registry's version against the running one", () => {
    test.each([
        ["older", "0.0.1"],
        ["equal", RUNNING],
        ["equal but for the build part", `${RUNNING}+build`],
        ["a pre-release of the running one", `${RUNNING}-beta.1`],
    ])("%s: nothing is changed or shown", async (_, latest) => {
        useRegistry({ latest });
        for (const server of [NAME, `${NAME}@0.0.0`]) {
            entries(server, NAME);
            writeState({ updaterPinnedSpec: `${NAME}@0.0.0`, updaterPinnedAt: 1 });
            toasts = [];
            await check();
            expectUnchanged(server, NAME);
            expect(toasts).toEqual([startToast]);
        }
        expect(registry.requests).toHaveLength(2);
    });

    test("an entry that already names a newer version than the registry stays", async () => {
        entries(`${NAME}@100.0.0`, NAME);
        writeState({ updaterPinnedSpec: `${NAME}@100.0.0`, updaterPinnedAt: 1 });
        await check();
        expectUnchanged(`${NAME}@100.0.0`, NAME);
        expect(toasts).toEqual([startToast]);
    });

    test("settings that already name the version are left alone until the restart", async () => {
        entries(`${NAME}@${NEWER}`, `${NAME}@${NEWER}`);
        writeState({ updaterPinnedSpec: `${NAME}@${NEWER}`, updaterPinnedAt: 1 });
        await check();
        expect(toasts).toEqual([startToast]);
        expect(readState().updaterPinnedAt).toBe(1);
    });

    test("the channel comes from the pinned version", async () => {
        useRegistry({ latest: "98.0.0", beta: "99.0.0-beta.2" });
        entries(`${NAME}@99.0.0-beta.1`);
        writeState({ updaterPinnedSpec: `${NAME}@99.0.0-beta.1`, updaterPinnedAt: 1 });
        await check();
        expectUnchanged(`${NAME}@99.0.0-beta.2`);
    });

    test.each([
        "banana",
        "npm:other@1.0.0",
        "file:/x",
        "v99.0.0",
        "099.0.0",
    ])("%p in place of a version leaves both files unchanged", async (latest) => {
        useRegistry({ latest });
        entries(NAME, NAME);
        await check();
        expectUnchanged(NAME, NAME);
        expect(toasts).toEqual([startToast, warningToast]);
    });
});

describe("entries that may not be changed", () => {
    test("a person's exact version gets a message when there is a newer one", async () => {
        entries(`${NAME}@0.49.1`, `${NAME}@0.49.1`);
        await check();
        expectUnchanged(`${NAME}@0.49.1`, `${NAME}@0.49.1`);
        expect(toasts).toEqual([startToast, pinnedToast(NEWER)]);
        expect(logLines()).toContain(
            "[auto-update-checker] Version was pinned by you; skipping auto-update",
        );
    });

    test("a person's exact version gets no message without a newer one", async () => {
        // Older than the pin, and newer than the pin but older than the running version.
        for (const latest of ["0.0.1", "0.0.3"]) {
            useRegistry({ latest });
            entries(`${NAME}@0.0.2`);
            writeState({});
            toasts = [];
            await check();
            expect(registry.requests).toHaveLength(1);
            expect(toasts).toEqual([startToast]);
        }
    });

    test.each([
        [
            "edited after the updater wrote it",
            { updaterPinnedSpec: `${NAME}@0.49.0`, updaterPinnedAt: 1 },
        ],
        ["with a note without a time", { updaterPinnedSpec: `${NAME}@0.49.1` }],
        [
            "with a note that is not a number",
            { updaterPinnedSpec: `${NAME}@0.49.1`, updaterPinnedAt: "1" },
        ],
        ["with a broken note", "{"],
    ])("an exact version %s belongs to the person", async (_, state) => {
        entries(`${NAME}@0.49.1`);
        writeState(state);
        await check();
        expectUnchanged(`${NAME}@0.49.1`);
        expect(toasts).toEqual([startToast, pinnedToast(NEWER)]);
    });

    test("@latest is left alone, with a log line about the risk and without a request", async () => {
        entries(`${NAME}@latest`, NAME);
        await check();
        expectUnchanged(`${NAME}@latest`, NAME);
        expect(toasts).toEqual([startToast]);
        expect(registry.requests).toEqual([]);
        expect(logLines()).toEqual([
            "[auto-update-checker] Explicit @latest leaves the active package unpinned; OpenCode may delete it mid-session.",
        ]);
    });

    test.each([
        "beta",
        "next",
        "^0.49.0",
        "~0.49",
        "1.x",
        "",
        "01.2.3",
    ])("@%s is left alone without a request", async (version) => {
        entries(`${NAME}@${version}`);
        await check();
        expectUnchanged(`${NAME}@${version}`);
        expect(toasts).toEqual([startToast]);
        expect(registry.requests).toEqual([]);
    });

    test("no entry of ours on the server side: nothing happens", async () => {
        entries("other", NAME);
        await check();
        expectUnchanged("other", NAME);
        expect(toasts).toEqual([startToast]);
        expect(registry.requests).toEqual([]);
    });

    test.each([
        [NAME, `${NAME}@latest`],
        [NAME, `${NAME}@beta`],
        [NAME, `${NAME}@0.49.1`],
        [`${NAME}@0.49.1`, NAME],
    ])("server %s with TUI %s: neither side is changed, and only the log says so", async (server, tui) => {
        entries(server, tui);
        await check();
        expectUnchanged(server, tui);
        expect(toasts).toEqual([startToast]);
        expect(registry.requests).toEqual([]);
        expect(logLines()).toEqual([
            "[auto-update-checker] only one of the server and TUI entries may be updated; leaving both alone",
        ]);
    });

    test("a server entry changed by hand during the request is left alone", async () => {
        entries(NAME, NAME);
        useRegistry(() => {
            entries(`${NAME}@latest`);
            return Response.json({ "dist-tags": { latest: NEWER } });
        });
        await check();
        expectUnchanged(`${NAME}@latest`, NAME);
        expect(toasts).toEqual([startToast]);
    });
});

describe("a source checkout", () => {
    let checkout: string;

    beforeEach(() => {
        checkout = join(sandbox.home, "checkout");
        mkdirSync(checkout);
        writeFileSync(
            join(checkout, "package.json"),
            JSON.stringify({ name: NAME, version: "0.15.6-dev" }),
        );
    });

    test("on the server side stops the check, also beside a registry entry", async () => {
        sandbox.settings(join(sandbox.globalDir, "opencode.json"), [checkout]);
        entries(NAME, NAME);
        await check();
        expect(toasts).toEqual([
            {
                title: "Magic Context 0.15.6-dev (dev)",
                message: "Running in local development mode.",
                variant: "info",
                duration: 3000,
            },
        ]);
        expect(registry.requests).toEqual([]);
        expectUnchanged(NAME, NAME);
    });

    test("on the TUI side holds the server entry", async () => {
        entries(NAME, checkout);
        await check();
        expectUnchanged(NAME);
        expect(registry.requests).toEqual([]);
    });
});

describe("when a check runs", () => {
    test("not within an hour of the last one, and then without any message", async () => {
        entries(NAME);
        writeState({ lastCheckedMs: Date.now() - HOUR + 60_000 });
        await check();
        expect(toasts).toEqual([]);
        expect(registry.requests).toEqual([]);
        expectUnchanged(NAME);
        expect(log).toHaveBeenCalledTimes(1);
    });

    test.each([
        ["older than an hour", { lastCheckedMs: Date.now() - HOUR - 1 }],
        ["in the future", { lastCheckedMs: Date.now() + 10 * HOUR }],
        ["not a number", { lastCheckedMs: "now" }],
        ["in a broken file", "{"],
    ])("a last time %s does not stop it", async (_, state) => {
        entries(NAME);
        writeState(state);
        await check();
        expect(registry.requests).toHaveLength(1);
        expectUnchanged(`${NAME}@${NEWER}`);
    });

    test("the time is written before the request, and the note about the pin stays", async () => {
        entries(`${NAME}@0.49.1`);
        const pin = { updaterPinnedSpec: `${NAME}@0.49.1`, updaterPinnedAt: 7 };
        writeState(pin);
        let during: Record<string, unknown> = {};
        useRegistry(() => {
            during = readState();
            return Response.json({ "dist-tags": { latest: RUNNING } });
        });
        await check();
        expect(during).toEqual({ ...pin, lastCheckedMs: expect.any(Number) });
        expect(readState()).toEqual(during);
    });

    test("a storage folder that cannot be written does not stop it", async () => {
        entries(NAME);
        mkdirSync(dirname(sandbox.storageDir), { recursive: true });
        writeFileSync(sandbox.storageDir, "a file in place of the folder");
        await check();
        expectUnchanged(`${NAME}@${NEWER}`);
        expect(toasts).toEqual([startToast, successToast]);
    });

    test("a cancel during the request changes nothing and gives no warning", async () => {
        entries(NAME, NAME);
        const controller = new AbortController();
        useRegistry(() => new Promise<Response>(() => {}) as unknown as Response);
        const done = check(controller.signal);
        await waitFor(() => registry.requests.length === 1);
        controller.abort();
        await done;
        expectUnchanged(NAME, NAME);
        expect(toasts).toEqual([startToast]);
    });
});

describe("starting the check", () => {
    const start = (enabled: boolean, signal: AbortSignal, startDelayMs?: number) =>
        startUpdateCheck(host(), {
            enabled,
            signal,
            startDelayMs,
            storageDir: sandbox.storageDir,
        });

    test("runs it later, without holding up the start", async () => {
        entries(NAME);
        start(true, new AbortController().signal, 30);
        expect(toasts).toEqual([]);
        await waitFor(() => toasts.length === 2);
        expectUnchanged(`${NAME}@${NEWER}`);
        expect(registry.requests).toHaveLength(1);
    });

    test("waits five seconds without keeping the process alive", () => {
        const timeouts = spyOn(globalThis, "setTimeout");
        const controller = new AbortController();
        try {
            start(true, controller.signal);
            expect(timeouts.mock.calls.map(([, delay]) => delay)).toEqual([5000]);
            const timer = timeouts.mock.results[0]?.value as NodeJS.Timeout;
            expect(timer.hasRef()).toBe(false);
        } finally {
            controller.abort();
            timeouts.mockRestore();
        }
    });

    test("does nothing when switched off or already cancelled", () => {
        const timeouts = spyOn(globalThis, "setTimeout");
        try {
            start(false, new AbortController().signal);
            start(true, AbortSignal.abort());
            expect(timeouts).not.toHaveBeenCalled();
        } finally {
            timeouts.mockRestore();
        }
    });

    test("a cancel while waiting removes the timer", () => {
        const timeouts = spyOn(globalThis, "setTimeout");
        const cleared = spyOn(globalThis, "clearTimeout");
        const controller = new AbortController();
        try {
            start(true, controller.signal);
            const timer = timeouts.mock.results[0]?.value;
            expect(cleared).not.toHaveBeenCalled();
            controller.abort();
            expect(cleared.mock.calls).toEqual([[timer]]);
        } finally {
            cleared.mockRestore();
            timeouts.mockRestore();
        }
    });

    test("an unexpected error ends in the log", async () => {
        // A project folder that is not a string makes the first path function throw.
        startUpdateCheck(
            { ...host(), directory: undefined as unknown as string },
            {
                enabled: true,
                signal: new AbortController().signal,
                startDelayMs: 0,
                storageDir: sandbox.storageDir,
            },
        );
        await waitFor(() => logLines().some((line) => line.includes("the update check failed")));
    });
});
