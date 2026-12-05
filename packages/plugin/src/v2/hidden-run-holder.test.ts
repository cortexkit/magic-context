import { expect, jest, test } from "bun:test";
import { mkdirSync, symlinkSync } from "node:fs";
import { join, sep } from "node:path";
import { createTestTempDir } from "../shared/test-temp-dir";
import type { HiddenChildHost, HiddenChildSetupBudget } from "./hidden-child-record";
import {
    hiddenRunPlacement,
    matchesHiddenRunLocation,
    supportsHolderArchive,
    supportsQuietHiddenChildren,
} from "./hidden-run-holder";

type CreateHolder = NonNullable<HiddenChildHost["createHolder"]>;

test("holder creation stops waiting at the holder's guard even if the host never answers", async () => {
    const { dir, cleanup } = createTestTempDir("oc2-holder-guard-");
    const entered = Promise.withResolvers<void>();
    const answer = Promise.withResolvers<void>();
    const deadline = Promise.withResolvers<never>();
    const timeout = new Error("holder creation timed out");
    let stage = "";
    const budget: HiddenChildSetupBudget = {
        get stage() {
            return stage;
        },
        setStage(value) {
            stage = value;
        },
        check() {},
        cleanupMs: 2_000,
        work: (start) => Promise.race([start(), deadline.promise]),
    };
    const placement = hiddenRunPlacement(
        async (input) => {
            entered.resolve();
            await answer.promise;
            return input;
        },
        dir,
        budget,
    );
    let refused: unknown;
    void placement.catch((error) => {
        refused = error;
    });
    try {
        await entered.promise;
        expect(stage).toBe("creating the background holder");
        deadline.reject(timeout);
        await new Promise<void>((resolve) => setImmediate(resolve));
        expect(refused).toBe(timeout);
    } finally {
        answer.resolve();
        await placement.catch(() => {});
        cleanup();
    }
});

test.each([
    ["2.0.22", true],
    ["2.1.0", true],
    ["2.3.1", true],
    ["2.3.2", true],
    ["2.4.2", true],
    ["2.3.0", false],
    ["2.5.0-beta.1", true],
    ["0.0.0-dev-1367", true],
    ["0.0.0-dev-20358", true],
    ["", true],
    [undefined, true],
] as const)("quiet hidden runs for version %p", (version, quiet) => {
    expect(supportsQuietHiddenChildren(version)).toBe(quiet);
});

test("holder and child location checks accept both Windows slash spellings", () => {
    const opencode = "D:/work/app";
    const plugin = "D:\\work\\app";
    expect(matchesHiddenRunLocation(plugin, opencode)).toBe(true);
    expect(matchesHiddenRunLocation(opencode, plugin)).toBe(true);
    expect(matchesHiddenRunLocation(plugin, "D:/work/elsewhere")).toBe(false);
    expect(matchesHiddenRunLocation(plugin, undefined)).toBe(false);
});

test("holder identity and host placement use the given location spelling", async () => {
    const { dir, cleanup } = createTestTempDir("oc2-holder-");
    try {
        const target = join(dir, "target");
        const link = join(dir, "link");
        mkdirSync(target);
        symlinkSync(target, link, "junction");
        const directories: string[] = [];
        const create: CreateHolder = async (input) => {
            directories.push(input.location.directory);
            return input;
        };
        const a = await hiddenRunPlacement(create, target);
        const b = await hiddenRunPlacement(create, link);
        const c = await hiddenRunPlacement(create, link);
        expect(directories).toEqual([target, link, link]);
        expect(a.parentID).not.toBe(b.parentID);
        expect(b.parentID).toBe(c.parentID);
        expect(b.id).not.toBe(c.id);
    } finally {
        cleanup();
    }
});

test("holder creation refuses a missing run directory without calling the host", async () => {
    const { dir, cleanup } = createTestTempDir("oc2-holder-");
    try {
        let calls = 0;
        await expect(
            hiddenRunPlacement(
                async (input) => {
                    calls++;
                    return input;
                },
                join(dir, "missing"),
            ),
        ).rejects.toThrow(/ENOENT/);
        expect(calls).toBe(0);
    } finally {
        cleanup();
    }
});

test("all three displaced holder candidates are reported without creating a child", async () => {
    const { dir, cleanup } = createTestTempDir("oc2-holder-");
    try {
        const ids: string[] = [];
        const archived: string[] = [];
        const create: CreateHolder = async (input) => {
            ids.push(input.id);
            return { ...input, location: { directory: join(dir, "elsewhere") } };
        };
        const error = await hiddenRunPlacement(create, dir, undefined, {
            update: async ({ sessionID }) => {
                archived.push(sessionID);
            },
            log() {},
        }).catch((error: Error) => error);
        expect(ids).toEqual([ids[0], `${ids[0]}_2`, `${ids[0]}_3`]);
        expect(archived).toEqual([]);
        expect(error).toBeInstanceOf(Error);
        expect((error as Error).message).toBe(
            `No background holder at ${dir}; displaced holders: ${ids.join(", ")}`,
        );
    } finally {
        cleanup();
    }
});

test("known old stable hosts skip holder archive, but newer and unknown hosts try it", () => {
    expect(supportsHolderArchive("2.0.22")).toBe(false);
    expect(supportsHolderArchive("2.3.2")).toBe(false);
    expect(supportsHolderArchive("2.4.2")).toBe(false);
    for (const version of ["2.4.3", "2.5.0", "0.0.0-dev-1367", undefined])
        expect(supportsHolderArchive(version)).toBe(true);
});

test("a host-normalized location does not make the holder look displaced", async () => {
    const { dir, cleanup } = createTestTempDir("oc2-holder-");
    try {
        const ids: string[] = [];
        const placement = await hiddenRunPlacement(async (input) => {
            ids.push(input.id);
            return { ...input, location: { directory: `${dir}${sep}` } };
        }, dir);
        expect(ids).toEqual([placement.parentID]);
    } finally {
        cleanup();
    }
});

test("concurrent first holder placements start one archive without waiting for it", async () => {
    const { dir, cleanup } = createTestTempDir("oc2-holder-archive-");
    jest.useFakeTimers({ doNotFake: ["setImmediate"] });
    const pending = Promise.withResolvers<void>();
    const started = Promise.withResolvers<void>();
    const holdersCreated = Promise.withResolvers<void>();
    const calls: string[] = [];
    const archive = {
        update: ({ sessionID }: { sessionID: string }) => {
            calls.push(sessionID);
            started.resolve();
            return pending.promise;
        },
        log() {},
    };
    let creates = 0;
    const create: CreateHolder = async (input) => {
        if (++creates === 2) holdersCreated.resolve();
        return input;
    };
    try {
        const placed = Promise.all([
            hiddenRunPlacement(create, dir, undefined, archive),
            hiddenRunPlacement(create, dir, undefined, archive),
        ]);
        let placements: Awaited<typeof placed> | undefined;
        void placed.then((value) => {
            placements = value;
        });
        await Promise.all([holdersCreated.promise, started.promise]);
        // Both holder creates have returned. Drain their continuations without
        // permitting the archive to finish or its timer to expire.
        await new Promise<void>((resolve) => setImmediate(resolve));
        if (!placements) throw new Error("holder placement waited for the archive");
        const [first, second] = placements;
        expect(calls).toEqual([first.parentID]);
        expect(second.parentID).toBe(first.parentID);
        expect(second.id).not.toBe(first.id);
    } finally {
        pending.resolve();
        await new Promise<void>((resolve) => setImmediate(resolve));
        jest.useRealTimers();
        cleanup();
    }
});

test("an already archived holder returned by create does not receive an update", async () => {
    const { dir, cleanup } = createTestTempDir("oc2-holder-archived-");
    try {
        const calls: string[] = [];
        const create: CreateHolder = async (input) => ({ ...input, time: { archived: 123 } });
        const placement = await hiddenRunPlacement(create, dir, undefined, {
            update: async ({ sessionID }: { sessionID: string }) => {
                calls.push(sessionID);
            },
            log() {},
        });
        expect(placement.parentID).toStartWith("ses_mc_bg_");
        expect(calls).toEqual([]);
    } finally {
        cleanup();
    }
});

test("failed archive attempts leave placements usable, retry on the next placement and log once", async () => {
    const { dir, cleanup } = createTestTempDir("oc2-holder-archive-refused-");
    try {
        let attempts = 0;
        const logs: string[] = [];
        const archive = {
            update: () => {
                if (++attempts === 1) throw new Error("host threw during archive");
                return Promise.reject(new Error("host rejected archive"));
            },
            log: (message: string) => logs.push(message),
        };
        const create: CreateHolder = async (input) => input;
        const first = await hiddenRunPlacement(create, dir, undefined, archive);
        await new Promise<void>((resolve) => setImmediate(resolve));
        expect(attempts).toBe(1);
        const second = await hiddenRunPlacement(create, dir, undefined, archive);
        await new Promise<void>((resolve) => setImmediate(resolve));
        expect(second.parentID).toBe(first.parentID);
        expect(attempts).toBe(2);
        expect(logs).toHaveLength(1);
        expect(logs[0]).toContain("host threw during archive");
    } finally {
        cleanup();
    }
});

test("a stalled archive expires without holding child placement or blocking the next attempt", async () => {
    const { dir, cleanup } = createTestTempDir("oc2-holder-archive-stalled-");
    jest.useFakeTimers({ doNotFake: ["setImmediate"] });
    const settle = () => new Promise<void>((resolve) => setImmediate(resolve));
    const pending = Promise.withResolvers<void>();
    const started = Promise.withResolvers<void>();
    try {
        let attempts = 0;
        const archive = {
            update: () => {
                if (++attempts !== 1) return Promise.resolve();
                started.resolve();
                return pending.promise;
            },
            log() {},
        };
        const create: CreateHolder = async (input) => input;
        let first: Awaited<ReturnType<typeof hiddenRunPlacement>> | undefined;
        void hiddenRunPlacement(create, dir, undefined, archive).then((value) => {
            first = value;
        });
        await started.promise;
        await settle();
        if (!first) throw new Error("holder placement waited for the archive");
        expect(attempts).toBe(1);

        jest.advanceTimersByTime(249);
        const second = await hiddenRunPlacement(create, dir, undefined, archive);
        expect(second.parentID).toBe(first.parentID);
        expect(attempts).toBe(1);

        jest.advanceTimersByTime(1);
        await settle();
        const afterExpiry = await hiddenRunPlacement(create, dir, undefined, archive);
        expect(afterExpiry.parentID).toBe(first.parentID);
        expect(attempts).toBe(2);
    } finally {
        pending.resolve();
        await settle();
        jest.useRealTimers();
        cleanup();
    }
});
