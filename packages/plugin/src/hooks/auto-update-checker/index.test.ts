import { afterEach, beforeEach, describe, expect, jest, mock, spyOn, test } from "bun:test";
import { existsSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import * as logger from "../../shared/logger";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";

const PACKAGE_NAME = "@cortexkit/opencode-magic-context";
const originalNpmRegistry = process.env.npm_config_registry;
const hasExplicitNonExactPluginVersion = (spec: string) =>
    spec.startsWith(`${PACKAGE_NAME}@`) &&
    !/^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$/.test(
        spec.slice(PACKAGE_NAME.length + 1),
    );

const checkerMocks = {
    extractChannel: mock(() => "latest"),
    findPluginEntry: mock(() => null),
    getCachedVersion: mock(() => null),
    getCurrentRuntimePackageJsonPath: mock(() => null),
    getLatestVersion: mock(async () => null),
    getLocalDevVersion: mock(() => null),
    hasExplicitNonExactPluginVersion: mock(hasExplicitNonExactPluginVersion),
    preparePluginUpdate: mock(async () => ({
        spec: "@cortexkit/opencode-magic-context@0.15.6",
        configPaths: ["/config/opencode.jsonc", "/config/tui.jsonc"],
    })),
};

const cacheMocks = {
    resolveInstallContext: mock(() => ({ installDir: "/tmp/opencode" })),
};

mock.module("./checker", () => checkerMocks);
mock.module("./cache", () => cacheMocks);

let importCounter = 0;

function freshIndexImport() {
    return import(`./index.ts?test=${importCounter++}`);
}

function createCtx() {
    const showToast = mock(() => Promise.resolve(undefined));
    return {
        ctx: {
            directory: "/test",
            client: { tui: { showToast } },
        },
        showToast,
    };
}

async function waitForCalls(fn: { mock: { calls: unknown[] } }, minCalls = 1): Promise<void> {
    const deadline = performance.now() + 10_000;

    while (fn.mock.calls.length < minCalls) {
        if (performance.now() > deadline) {
            const name = fn === checkerMocks.findPluginEntry ? "plugin lookup" : "update toast";
            throw new Error(`Timed out waiting for ${minCalls} ${name} call(s)`);
        }
        await new Promise((resolve) => setTimeout(resolve, 0));
    }
}

const tempDirs: string[] = [];

function makeTempStorageDir(): string {
    const dir = createTestTempDirFromPath(join(tmpdir(), "mc-auto-update-test-"));
    tempDirs.push(dir);
    return dir;
}

afterEach(() => {
    jest.useRealTimers();
    mock.restore();
    if (originalNpmRegistry === undefined) delete process.env.npm_config_registry;
    else process.env.npm_config_registry = originalNpmRegistry;
    while (tempDirs.length > 0) {
        const dir = tempDirs.pop();
        if (!dir) continue;
        try {
            try {
                rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
            } catch {
                /* Ignore EBUSY on Windows */
            }
        } catch {
            // Best-effort cleanup
        }
    }
});

describe("auto-update-checker/index", () => {
    test("passes the configured registry through the legacy hook", async () => {
        process.env.npm_config_registry = "https://mirror.example/npm/";
        checkerMocks.findPluginEntry.mockImplementation(() => ({
            entry: PACKAGE_NAME,
            isPinned: false,
            pinnedVersion: null,
            configPath: "/test/opencode.json",
        }));
        checkerMocks.getCachedVersion.mockImplementation(() => "0.15.6");
        const { createAutoUpdateCheckerHook } = await freshIndexImport();
        const { ctx } = createCtx();
        const controller = new AbortController();
        try {
            createAutoUpdateCheckerHook(ctx as never, {
                initDelayMs: 0,
                showStartupToast: false,
                signal: controller.signal,
            });
            await waitForCalls(checkerMocks.getLatestVersion);
            expect(checkerMocks.getLatestVersion).toHaveBeenCalledWith(
                "latest",
                expect.objectContaining({ registryUrl: "https://mirror.example/npm" }),
            );
        } finally {
            controller.abort();
        }
    });

    beforeEach(() => {
        checkerMocks.extractChannel.mockReset();
        checkerMocks.extractChannel.mockImplementation(() => "latest");
        checkerMocks.findPluginEntry.mockReset();
        checkerMocks.findPluginEntry.mockImplementation(() => null);
        checkerMocks.getCachedVersion.mockReset();
        checkerMocks.getCachedVersion.mockImplementation(() => null);
        checkerMocks.getCurrentRuntimePackageJsonPath.mockReset();
        checkerMocks.getCurrentRuntimePackageJsonPath.mockImplementation(() => null);
        checkerMocks.getLatestVersion.mockReset();
        checkerMocks.getLatestVersion.mockImplementation(async () => null);
        checkerMocks.getLocalDevVersion.mockReset();
        checkerMocks.getLocalDevVersion.mockImplementation(() => null);
        checkerMocks.hasExplicitNonExactPluginVersion.mockReset();
        checkerMocks.hasExplicitNonExactPluginVersion.mockImplementation(
            hasExplicitNonExactPluginVersion,
        );
        checkerMocks.preparePluginUpdate.mockReset();
        checkerMocks.preparePluginUpdate.mockImplementation(async () => ({
            spec: "@cortexkit/opencode-magic-context@0.15.6",
            configPaths: ["/config/opencode.jsonc", "/config/tui.jsonc"],
        }));

        cacheMocks.resolveInstallContext.mockReset();
        cacheMocks.resolveInstallContext.mockImplementation(() => ({
            installDir: "/tmp/opencode",
        }));
    });

    test("uses resolved install root for auto-update installs", async () => {
        const { getAutoUpdateInstallDir } = await freshIndexImport();

        expect(getAutoUpdateInstallDir()).toBe("/tmp/opencode");
    });

    test("shows development toast and skips background update for local dev installs", async () => {
        checkerMocks.getLocalDevVersion.mockImplementation(() => "0.15.6-dev");
        const { createAutoUpdateCheckerHook } = await freshIndexImport();
        const { ctx, showToast } = createCtx();

        // initDelayMs: 0 fires the check immediately so the test doesn't wait 5s.
        // storageDir is provided so the dedup file isn't written into the test
        // process's home dir.
        createAutoUpdateCheckerHook(ctx as Parameters<typeof createAutoUpdateCheckerHook>[0], {
            initDelayMs: 0,
            storageDir: makeTempStorageDir(),
        });
        await waitForCalls(showToast);

        expect(showToast).toHaveBeenCalledWith({
            body: {
                title: "Magic Context 0.15.6-dev (dev)",
                message: "Running in local development mode.",
                variant: "info",
                duration: 3000,
            },
        });
        expect(checkerMocks.findPluginEntry).not.toHaveBeenCalled();
        expect(checkerMocks.getLatestVersion).not.toHaveBeenCalled();
    });

    test("event hook is a no-op", async () => {
        checkerMocks.getLocalDevVersion.mockImplementation(() => "0.15.6-dev");
        const { createAutoUpdateCheckerHook } = await freshIndexImport();
        const { ctx, showToast } = createCtx();
        jest.useFakeTimers();

        const hook = createAutoUpdateCheckerHook(
            ctx as Parameters<typeof createAutoUpdateCheckerHook>[0],
            {
                initDelayMs: 0,
                storageDir: makeTempStorageDir(),
            },
        );
        jest.advanceTimersByTime(0);
        expect(showToast).toHaveBeenCalledTimes(1);

        // Firing synthetic events must not trigger more checks
        await hook({ event: { type: "session.created", properties: {} } });
        await hook({ event: { type: "session.created", properties: { info: {} } } });
        await hook({ event: { type: "message.updated", properties: {} } });

        expect(jest.getTimerCount()).toBe(0);
        expect(showToast).toHaveBeenCalledTimes(1);
    });

    test("disabled hook never schedules a check", async () => {
        checkerMocks.getLocalDevVersion.mockImplementation(() => "0.15.6-dev");
        const { createAutoUpdateCheckerHook } = await freshIndexImport();
        const { ctx, showToast } = createCtx();
        jest.useFakeTimers();

        createAutoUpdateCheckerHook(ctx as Parameters<typeof createAutoUpdateCheckerHook>[0], {
            enabled: false,
            initDelayMs: 0,
            storageDir: makeTempStorageDir(),
        });

        expect(jest.getTimerCount()).toBe(0);
        jest.advanceTimersByTime(0);
        expect(showToast).not.toHaveBeenCalled();
        expect(checkerMocks.getLatestVersion).not.toHaveBeenCalled();
    });

    test("auto_update: false makes no npm request (#854)", async () => {
        checkerMocks.findPluginEntry.mockImplementation(() => ({
            entry: "@cortexkit/opencode-magic-context",
            pinnedVersion: null,
            isPinned: false,
            configPath: "/config/opencode.jsonc",
        }));
        checkerMocks.getCachedVersion.mockImplementation(() => "0.15.5");
        checkerMocks.getLatestVersion.mockImplementation(async () => "0.15.6");
        const { autoUpdateCheckerOptionsFromConfig, createAutoUpdateCheckerHook } =
            await freshIndexImport();
        const { ctx, showToast } = createCtx();
        jest.useFakeTimers();

        createAutoUpdateCheckerHook(ctx as Parameters<typeof createAutoUpdateCheckerHook>[0], {
            ...autoUpdateCheckerOptionsFromConfig(false),
            showStartupToast: false,
            initDelayMs: 0,
            storageDir: makeTempStorageDir(),
        });

        jest.advanceTimersByTime(0);
        expect(checkerMocks.getLatestVersion).not.toHaveBeenCalled();
        expect(showToast).not.toHaveBeenCalled();
    });

    test("auto_update unset or true keeps the check enabled", async () => {
        const { autoUpdateCheckerOptionsFromConfig } = await freshIndexImport();
        expect(autoUpdateCheckerOptionsFromConfig(undefined)).toEqual({
            enabled: true,
            autoUpdate: true,
        });
        expect(autoUpdateCheckerOptionsFromConfig(true)).toEqual({
            enabled: true,
            autoUpdate: true,
        });
    });

    test("on-disk timestamp dedupes concurrent plugin instances", async () => {
        checkerMocks.getLocalDevVersion.mockImplementation(() => "0.15.6-dev");
        const { createAutoUpdateCheckerHook } = await freshIndexImport();
        const sharedDir = makeTempStorageDir();

        const ctxA = createCtx();
        const ctxB = createCtx();
        jest.useFakeTimers();

        // First instance claims the slot
        createAutoUpdateCheckerHook(ctxA.ctx as Parameters<typeof createAutoUpdateCheckerHook>[0], {
            initDelayMs: 0,
            storageDir: sharedDir,
        });
        jest.advanceTimersByTime(0);

        // Second instance starts after the first wrote the timestamp;
        // a 1-hour interval (default) means it must skip.
        createAutoUpdateCheckerHook(ctxB.ctx as Parameters<typeof createAutoUpdateCheckerHook>[0], {
            initDelayMs: 0,
            storageDir: sharedDir,
        });
        jest.advanceTimersByTime(0);

        expect(ctxA.showToast).toHaveBeenCalledTimes(1);
        expect(ctxB.showToast).not.toHaveBeenCalled();
    });

    test("expired timestamp allows a new check to run", async () => {
        checkerMocks.getLocalDevVersion.mockImplementation(() => "0.15.6-dev");
        const { createAutoUpdateCheckerHook } = await freshIndexImport();
        const dir = makeTempStorageDir();

        // Pre-write a stale timestamp (2 hours ago, well past the 1-hour default)
        const stale = Date.now() - 2 * 60 * 60 * 1000;
        writeFileSync(
            join(dir, "last-update-check.json"),
            JSON.stringify({ lastCheckedMs: stale }),
            "utf-8",
        );

        const { ctx, showToast } = createCtx();
        createAutoUpdateCheckerHook(ctx as Parameters<typeof createAutoUpdateCheckerHook>[0], {
            initDelayMs: 0,
            storageDir: dir,
        });
        await waitForCalls(showToast);

        expect(showToast).toHaveBeenCalledTimes(1);

        // The new instance should have refreshed the timestamp
        const updated = JSON.parse(readFileSync(join(dir, "last-update-check.json"), "utf-8")) as {
            lastCheckedMs: number;
        };
        expect(updated.lastCheckedMs).toBeGreaterThan(stale);
    });

    test("fails open when storageDir is null (no dedup, check still runs)", async () => {
        checkerMocks.getLocalDevVersion.mockImplementation(() => "0.15.6-dev");
        const { createAutoUpdateCheckerHook } = await freshIndexImport();
        const { ctx, showToast } = createCtx();

        createAutoUpdateCheckerHook(ctx as Parameters<typeof createAutoUpdateCheckerHook>[0], {
            initDelayMs: 0,
            // No storageDir — fail-open path
        });
        await waitForCalls(showToast);

        expect(showToast).toHaveBeenCalledTimes(1);
    });

    test("corrupt timestamp file is overwritten and check runs", async () => {
        checkerMocks.getLocalDevVersion.mockImplementation(() => "0.15.6-dev");
        const { createAutoUpdateCheckerHook } = await freshIndexImport();
        const dir = makeTempStorageDir();

        // Write garbage that JSON.parse can't handle
        writeFileSync(join(dir, "last-update-check.json"), "{not-json", "utf-8");

        const { ctx, showToast } = createCtx();
        createAutoUpdateCheckerHook(ctx as Parameters<typeof createAutoUpdateCheckerHook>[0], {
            initDelayMs: 0,
            storageDir: dir,
        });
        await waitForCalls(showToast);

        expect(showToast).toHaveBeenCalledTimes(1);
        // File should now be valid JSON
        const written = JSON.parse(readFileSync(join(dir, "last-update-check.json"), "utf-8")) as {
            lastCheckedMs: number;
        };
        expect(typeof written.lastCheckedMs).toBe("number");
    });

    test("aborted signal cancels the pending check", async () => {
        checkerMocks.getLocalDevVersion.mockImplementation(() => "0.15.6-dev");
        const { createAutoUpdateCheckerHook } = await freshIndexImport();
        const { ctx, showToast } = createCtx();
        jest.useFakeTimers();

        const abort = new AbortController();
        // Abort while the initialization timer is still pending.
        createAutoUpdateCheckerHook(ctx as Parameters<typeof createAutoUpdateCheckerHook>[0], {
            initDelayMs: 1000,
            storageDir: makeTempStorageDir(),
            signal: abort.signal,
        });

        expect(jest.getTimerCount()).toBe(1);
        abort.abort();
        expect(jest.getTimerCount()).toBe(0);
        jest.advanceTimersByTime(1_000);

        expect(showToast).not.toHaveBeenCalled();
    });

    test("shows success toast after pinning a bare plugin entry", async () => {
        checkerMocks.findPluginEntry.mockImplementation(() => ({
            entry: "@cortexkit/opencode-magic-context",
            pinnedVersion: null,
            isPinned: false,
            configPath: "/config/opencode.jsonc",
        }));
        checkerMocks.getCachedVersion.mockImplementation(() => "0.15.5");
        checkerMocks.getLatestVersion.mockImplementation(async () => "0.15.6");

        const { createAutoUpdateCheckerHook } = await freshIndexImport();
        const storageDir = makeTempStorageDir();
        const { ctx, showToast } = createCtx();
        createAutoUpdateCheckerHook(ctx as Parameters<typeof createAutoUpdateCheckerHook>[0], {
            showStartupToast: false,
            initDelayMs: 0,
            storageDir,
        });
        await waitForCalls(showToast);

        expect(checkerMocks.preparePluginUpdate).toHaveBeenCalledWith(
            "/test",
            expect.objectContaining({ entry: "@cortexkit/opencode-magic-context" }),
            "0.15.6",
            expect.objectContaining({ signal: expect.any(AbortSignal) }),
        );
        expect(showToast).toHaveBeenCalledWith({
            body: {
                title: "Magic Context Update Ready",
                message: "v0.15.5 → v0.15.6\nRestart OpenCode to apply.",
                variant: "success",
                duration: 8000,
            },
        });
        const state = JSON.parse(
            readFileSync(join(storageDir, "last-update-check.json"), "utf-8"),
        ) as Record<string, unknown>;
        expect(state.updaterPinnedSpec).toBe(`${PACKAGE_NAME}@0.15.6`);
        expect(state.updaterPinnedAt).toBeNumber();
    });

    test("continues auto-update from the exact spec written by the previous update", async () => {
        let entry = PACKAGE_NAME;
        let currentVersion = "0.15.5";
        let latestVersion = "0.15.6";
        checkerMocks.findPluginEntry.mockImplementation(() => ({
            entry,
            pinnedVersion: entry === PACKAGE_NAME ? null : currentVersion,
            isPinned: entry !== PACKAGE_NAME,
            configPath: "/config/opencode.jsonc",
        }));
        checkerMocks.getCachedVersion.mockImplementation(() => currentVersion);
        checkerMocks.getLatestVersion.mockImplementation(async () => latestVersion);
        checkerMocks.preparePluginUpdate.mockImplementation(async (...args: unknown[]) => ({
            spec: `${PACKAGE_NAME}@${String(args[2])}`,
            configPaths: ["/config/opencode.jsonc", "/config/tui.jsonc"],
        }));

        const logSpy = spyOn(logger, "log");
        const { createAutoUpdateCheckerHook } = await freshIndexImport();
        const storageDir = makeTempStorageDir();
        const first = createCtx();
        createAutoUpdateCheckerHook(
            first.ctx as Parameters<typeof createAutoUpdateCheckerHook>[0],
            {
                showStartupToast: false,
                initDelayMs: 0,
                checkIntervalMs: 0,
                storageDir,
            },
        );
        await waitForCalls(first.showToast);

        entry = `${PACKAGE_NAME}@0.15.6`;
        currentVersion = "0.15.6";
        latestVersion = "0.15.7";
        const second = createCtx();
        createAutoUpdateCheckerHook(
            second.ctx as Parameters<typeof createAutoUpdateCheckerHook>[0],
            {
                showStartupToast: false,
                initDelayMs: 0,
                checkIntervalMs: 0,
                storageDir,
            },
        );
        await waitForCalls(second.showToast);

        expect(checkerMocks.preparePluginUpdate).toHaveBeenCalledTimes(2);
        expect(checkerMocks.preparePluginUpdate.mock.calls[1]?.[2]).toBe("0.15.7");
        expect(logSpy).toHaveBeenCalledWith(
            "[auto-update-checker] Version was pinned by the updater; continuing auto-update",
        );
        const state = JSON.parse(
            readFileSync(join(storageDir, "last-update-check.json"), "utf-8"),
        ) as Record<string, unknown>;
        expect(state.updaterPinnedSpec).toBe(`${PACKAGE_NAME}@0.15.7`);
    });

    test("leaves explicit @latest untouched and logs the active-package risk", async () => {
        checkerMocks.findPluginEntry.mockImplementation(() => ({
            entry: "@cortexkit/opencode-magic-context@latest",
            pinnedVersion: null,
            isPinned: false,
            configPath: "/config/opencode.jsonc",
        }));
        const logSpy = spyOn(logger, "log");
        const { createAutoUpdateCheckerHook } = await freshIndexImport();
        const { ctx, showToast } = createCtx();

        createAutoUpdateCheckerHook(ctx as Parameters<typeof createAutoUpdateCheckerHook>[0], {
            showStartupToast: false,
            initDelayMs: 0,
            storageDir: makeTempStorageDir(),
        });
        await waitForCalls(checkerMocks.findPluginEntry);

        expect(logSpy).toHaveBeenCalledWith(
            "[auto-update-checker] Explicit @latest leaves the active package unpinned; OpenCode may delete it mid-session.",
        );
        expect(checkerMocks.getCachedVersion).toHaveBeenCalledWith();
        expect(checkerMocks.getLatestVersion).not.toHaveBeenCalled();
        expect(checkerMocks.preparePluginUpdate).not.toHaveBeenCalled();
        expect(showToast).not.toHaveBeenCalled();
    });

    test("leaves an explicit version range untouched", async () => {
        checkerMocks.findPluginEntry.mockImplementation(() => ({
            entry: "@cortexkit/opencode-magic-context@^0.15.0",
            pinnedVersion: "^0.15.0",
            isPinned: true,
            configPath: "/config/opencode.jsonc",
        }));
        const { createAutoUpdateCheckerHook } = await freshIndexImport();
        const { ctx, showToast } = createCtx();

        createAutoUpdateCheckerHook(ctx as Parameters<typeof createAutoUpdateCheckerHook>[0], {
            showStartupToast: false,
            initDelayMs: 0,
            storageDir: makeTempStorageDir(),
        });
        await waitForCalls(checkerMocks.findPluginEntry);

        expect(checkerMocks.getLatestVersion).not.toHaveBeenCalled();
        expect(checkerMocks.preparePluginUpdate).not.toHaveBeenCalled();
        expect(showToast).not.toHaveBeenCalled();
    });

    test("shows notification-only toast when auto-update is disabled", async () => {
        checkerMocks.findPluginEntry.mockImplementation(() => ({
            entry: "@cortexkit/opencode-magic-context",
            pinnedVersion: null,
            isPinned: false,
            configPath: "/config/opencode.jsonc",
        }));
        checkerMocks.getCachedVersion.mockImplementation(() => "0.15.5");
        checkerMocks.getLatestVersion.mockImplementation(async () => "0.15.6");
        const { createAutoUpdateCheckerHook } = await freshIndexImport();
        const { ctx, showToast } = createCtx();

        createAutoUpdateCheckerHook(ctx as Parameters<typeof createAutoUpdateCheckerHook>[0], {
            showStartupToast: false,
            autoUpdate: false,
            initDelayMs: 0,
            storageDir: makeTempStorageDir(),
        });
        await waitForCalls(showToast);

        expect(showToast).toHaveBeenCalledWith({
            body: {
                title: "Magic Context 0.15.6",
                message: "v0.15.6 available. Auto-update is disabled.",
                variant: "info",
                duration: 8000,
            },
        });
        expect(checkerMocks.preparePluginUpdate).not.toHaveBeenCalled();
    });

    test("shows pinned-version notification without installing", async () => {
        checkerMocks.findPluginEntry.mockImplementation(() => ({
            entry: "@cortexkit/opencode-magic-context@0.15.5",
            pinnedVersion: "0.15.5",
            isPinned: true,
            configPath: "/config/opencode.jsonc",
        }));
        checkerMocks.getCachedVersion.mockImplementation(() => "0.15.5");
        checkerMocks.getLatestVersion.mockImplementation(async () => "0.15.6");
        const { createAutoUpdateCheckerHook } = await freshIndexImport();
        const { ctx, showToast } = createCtx();

        createAutoUpdateCheckerHook(ctx as Parameters<typeof createAutoUpdateCheckerHook>[0], {
            showStartupToast: false,
            initDelayMs: 0,
            storageDir: makeTempStorageDir(),
        });
        await waitForCalls(showToast);

        expect(showToast).toHaveBeenCalledWith({
            body: {
                title: "Magic Context 0.15.6",
                message:
                    "v0.15.6 available. This version was pinned by you; update your OpenCode plugin config to upgrade.",
                variant: "info",
                duration: 8000,
            },
        });
        expect(checkerMocks.preparePluginUpdate).not.toHaveBeenCalled();
    });

    test("treats an edited exact pin as user-authored", async () => {
        const storageDir = makeTempStorageDir();
        writeFileSync(
            join(storageDir, "last-update-check.json"),
            JSON.stringify({
                lastCheckedMs: 0,
                updaterPinnedSpec: `${PACKAGE_NAME}@0.15.4`,
                updaterPinnedAt: Date.now(),
            }),
        );
        checkerMocks.findPluginEntry.mockImplementation(() => ({
            entry: `${PACKAGE_NAME}@0.15.5`,
            pinnedVersion: "0.15.5",
            isPinned: true,
            configPath: "/config/opencode.jsonc",
        }));
        checkerMocks.getCachedVersion.mockImplementation(() => "0.15.5");
        checkerMocks.getLatestVersion.mockImplementation(async () => "0.15.6");
        const logSpy = spyOn(logger, "log");
        const { createAutoUpdateCheckerHook } = await freshIndexImport();
        const { ctx, showToast } = createCtx();

        createAutoUpdateCheckerHook(ctx as Parameters<typeof createAutoUpdateCheckerHook>[0], {
            showStartupToast: false,
            initDelayMs: 0,
            storageDir,
        });
        await waitForCalls(showToast);

        expect(showToast).toHaveBeenCalledWith({
            body: {
                title: "Magic Context 0.15.6",
                message:
                    "v0.15.6 available. This version was pinned by you; update your OpenCode plugin config to upgrade.",
                variant: "info",
                duration: 8000,
            },
        });
        expect(logSpy).toHaveBeenCalledWith(
            "[auto-update-checker] Version was pinned by you; skipping auto-update",
        );
        expect(checkerMocks.preparePluginUpdate).not.toHaveBeenCalled();
    });

    test("fails closed for pinned entries when provenance is absent or has the old shape", async () => {
        checkerMocks.findPluginEntry.mockImplementation(() => ({
            entry: `${PACKAGE_NAME}@0.15.5`,
            pinnedVersion: "0.15.5",
            isPinned: true,
            configPath: "/config/opencode.jsonc",
        }));
        checkerMocks.getCachedVersion.mockImplementation(() => "0.15.5");
        checkerMocks.getLatestVersion.mockImplementation(async () => "0.15.6");
        const { createAutoUpdateCheckerHook } = await freshIndexImport();

        for (const stateShape of ["absent", "old"] as const) {
            const storageDir = makeTempStorageDir();
            if (stateShape === "old") {
                writeFileSync(
                    join(storageDir, "last-update-check.json"),
                    JSON.stringify({ lastCheckedMs: 0 }),
                );
            }
            const { ctx, showToast } = createCtx();
            createAutoUpdateCheckerHook(ctx as Parameters<typeof createAutoUpdateCheckerHook>[0], {
                showStartupToast: false,
                initDelayMs: 0,
                storageDir,
            });
            await waitForCalls(showToast);
            expect(showToast.mock.calls[0]?.[0]).toEqual({
                body: expect.objectContaining({
                    message: expect.stringContaining("pinned by you"),
                }),
            });
        }
        expect(checkerMocks.preparePluginUpdate).not.toHaveBeenCalled();
    });

    test("auto-update false wins over updater-owned pin provenance", async () => {
        const spec = `${PACKAGE_NAME}@0.15.5`;
        const storageDir = makeTempStorageDir();
        writeFileSync(
            join(storageDir, "last-update-check.json"),
            JSON.stringify({
                lastCheckedMs: 0,
                updaterPinnedSpec: spec,
                updaterPinnedAt: Date.now(),
            }),
        );
        checkerMocks.findPluginEntry.mockImplementation(() => ({
            entry: spec,
            pinnedVersion: "0.15.5",
            isPinned: true,
            configPath: "/config/opencode.jsonc",
        }));
        checkerMocks.getCachedVersion.mockImplementation(() => "0.15.5");
        checkerMocks.getLatestVersion.mockImplementation(async () => "0.15.6");
        const { createAutoUpdateCheckerHook } = await freshIndexImport();
        const { ctx, showToast } = createCtx();

        createAutoUpdateCheckerHook(ctx as Parameters<typeof createAutoUpdateCheckerHook>[0], {
            showStartupToast: false,
            autoUpdate: false,
            initDelayMs: 0,
            storageDir,
        });
        await waitForCalls(showToast);

        expect(showToast.mock.calls[0]?.[0]).toEqual({
            body: expect.objectContaining({
                message: "v0.15.6 available. Auto-update is disabled.",
            }),
        });
        expect(checkerMocks.preparePluginUpdate).not.toHaveBeenCalled();
    });

    test("shows warning toast when latest version fetch fails", async () => {
        checkerMocks.findPluginEntry.mockImplementation(() => ({
            entry: "@cortexkit/opencode-magic-context",
            pinnedVersion: null,
            isPinned: false,
            configPath: "/config/opencode.jsonc",
        }));
        checkerMocks.getCachedVersion.mockImplementation(() => "0.15.5");
        checkerMocks.getLatestVersion.mockImplementation(async () => null);
        const { createAutoUpdateCheckerHook } = await freshIndexImport();
        const { ctx, showToast } = createCtx();

        createAutoUpdateCheckerHook(ctx as Parameters<typeof createAutoUpdateCheckerHook>[0], {
            showStartupToast: false,
            initDelayMs: 0,
            storageDir: makeTempStorageDir(),
        });
        await waitForCalls(showToast);

        expect(showToast).toHaveBeenCalledWith({
            body: {
                title: "Magic Context update check failed",
                message:
                    "Could not check npm for @cortexkit/opencode-magic-context updates. Continuing with the cached version.",
                variant: "warning",
                duration: 8000,
            },
        });
    });

    test("shows install failure toast without telling users to restart", async () => {
        checkerMocks.findPluginEntry.mockImplementation(() => ({
            entry: "@cortexkit/opencode-magic-context",
            pinnedVersion: null,
            isPinned: false,
            configPath: "/config/opencode.jsonc",
        }));
        checkerMocks.getCachedVersion.mockImplementation(() => "0.15.5");
        checkerMocks.getLatestVersion.mockImplementation(async () => "0.15.6");
        checkerMocks.preparePluginUpdate.mockImplementation(async () => null);
        const { createAutoUpdateCheckerHook } = await freshIndexImport();
        const { ctx, showToast } = createCtx();

        createAutoUpdateCheckerHook(ctx as Parameters<typeof createAutoUpdateCheckerHook>[0], {
            showStartupToast: false,
            initDelayMs: 0,
            storageDir: makeTempStorageDir(),
        });
        await waitForCalls(showToast);

        expect(showToast).toHaveBeenCalledWith({
            body: {
                title: "Magic Context 0.15.6",
                message: "v0.15.6 available, but auto-update failed to update both plugin configs.",
                variant: "error",
                duration: 8000,
            },
        });
    });

    test("timestamp file is created in the configured storageDir", async () => {
        checkerMocks.getLocalDevVersion.mockImplementation(() => "0.15.6-dev");
        const { createAutoUpdateCheckerHook } = await freshIndexImport();
        const dir = makeTempStorageDir();
        const { ctx, showToast } = createCtx();
        const now = new Date("2026-08-11T12:00:00Z");
        const delay = 10;
        jest.useFakeTimers();
        jest.setSystemTime(now);

        createAutoUpdateCheckerHook(ctx as Parameters<typeof createAutoUpdateCheckerHook>[0], {
            initDelayMs: delay,
            storageDir: dir,
        });

        const file = join(dir, "last-update-check.json");
        jest.advanceTimersByTime(delay - 1);
        expect(existsSync(file)).toBe(false);
        jest.advanceTimersByTime(1);
        expect(showToast).toHaveBeenCalledTimes(1);
        expect(existsSync(file)).toBe(true);
        const written = JSON.parse(readFileSync(file, "utf-8")) as { lastCheckedMs: number };
        expect(written.lastCheckedMs).toBe(now.getTime() + delay);
    });
});
