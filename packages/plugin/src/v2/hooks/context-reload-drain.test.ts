import { expect, jest, spyOn, test } from "bun:test";
import { writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import * as rebase from "../../features/magic-context/store-generation-rebase";
import * as tokenizer from "../../hooks/magic-context/read-session-formatting";
import * as systemPrompt from "../../hooks/magic-context/system-prompt-hash";
import * as notifications from "../../shared/rpc-notifications";
import { NativeFoldReplay } from "../fold/native-replay";
import { FoldOwner } from "../fold/owner";
import { V2StoreReader, V2StoreReaderPool } from "../store-reader";
import { type Oc2ContextFixture, oc2ContextFixture } from "./__tests__/oc2-context.fixture";
import { HiddenChildHook } from "./hidden-child";
import { HEAD_IDS } from "./payload";
import { V2ContextRefusal } from "./refusal";
import * as storageGate from "./storage-gate";
import type { SessionContext } from "./types";

const reloadMessage = "Magic Context was reloading [MC-S06]. Send the message again.";
const area = "context-reload-drain";
const off = { compaction: { enabled: false } };

function gate() {
    const entered = Promise.withResolvers<void>();
    const release = Promise.withResolvers<void>();
    return {
        entered: entered.promise,
        async pause() {
            entered.resolve();
            await release.promise;
        },
        release: () => release.resolve(),
    };
}

type Gate = ReturnType<typeof gate>;
type Window = "usage" | "rebase" | "system prompt" | "tokenizer" | "session lookup";

function pauseWindow(f: Oc2ContextFixture, window: Window, barrier: Gate) {
    switch (window) {
        case "rebase": {
            const original = rebase.rebaseSessionCoordinatesAsync;
            return spyOn(rebase, "rebaseSessionCoordinatesAsync").mockImplementationOnce(
                async (options) => {
                    await barrier.pause();
                    return original(options);
                },
            );
        }
        case "system prompt": {
            const original = systemPrompt.createSystemPromptHashHandler;
            return spyOn(systemPrompt, "createSystemPromptHashHandler").mockImplementationOnce(
                (options) => {
                    const result = original(options);
                    const handler = result.handler;
                    return {
                        ...result,
                        handler: async (...args) => {
                            await barrier.pause();
                            return handler(...args);
                        },
                    };
                },
            );
        }
        case "tokenizer": {
            const original = tokenizer.preloadTokenizer;
            return spyOn(tokenizer, "preloadTokenizer").mockImplementationOnce(async () => {
                await barrier.pause();
                return original();
            });
        }
        case "session lookup": {
            const original = f.hostSession.get;
            return spyOn(f.hostSession, "get").mockImplementationOnce(async (options) => {
                await barrier.pause();
                return original(options);
            });
        }
        case "usage":
            return undefined;
    }
}

async function atGate<T, U>(entered: Promise<U>, pending: Promise<T>): Promise<U> {
    return Promise.race([
        entered,
        pending.then(() => {
            throw new Error("The hook settled before reaching the gate");
        }),
    ]);
}

function watchPoolDrain() {
    const started = Promise.withResolvers<V2StoreReaderPool>();
    const original = V2StoreReaderPool.prototype.closeWhenIdle;
    const spy = spyOn(V2StoreReaderPool.prototype, "closeWhenIdle").mockImplementation(function (
        this: V2StoreReaderPool,
        timeoutMs,
    ) {
        const pending = original.call(this, timeoutMs);
        started.resolve(this);
        return pending;
    });
    return { started: started.promise, restore: () => spy.mockRestore() };
}

function expectReload(error: unknown) {
    expect(error).toBeInstanceOf(V2ContextRefusal);
    expect(error).toHaveProperty("message", reloadMessage);
}

function spyOnNextStep(f: Oc2ContextFixture, window: Window) {
    switch (window) {
        case "usage":
            return spyOn(rebase, "rebaseSessionCoordinatesAsync");
        case "rebase":
            return spyOn(systemPrompt, "createSystemPromptHashHandler");
        case "system prompt":
            return spyOn(tokenizer, "preloadTokenizer");
        case "tokenizer":
            return spyOn(f.hostSession, "get");
        case "session lookup":
            return spyOn(V2StoreReaderPool.prototype, "open");
    }
}

async function pausedContext(window: Window, expire = false, compactionOff = false) {
    const barrier = gate();
    let pauseUsage = false;
    const f = await oc2ContextFixture(1071, {
        area,
        configOverrides: compactionOff ? off : {},
        listModels: async () => {
            if (pauseUsage) await barrier.pause();
            return [];
        },
    });
    if (compactionOff)
        writeFileSync(join(dirname(process.env.HOME!), "ARCHITECTURE.md"), "Reload test notes.");
    const seam = pauseWindow(f, window, barrier);
    const drain = watchPoolDrain();
    const interrupt = spyOn(f.hostSession, "interrupt");
    const notice = spyOn(notifications, "pushNotification");
    jest.useFakeTimers({ doNotFake: ["Date", "setImmediate"] });
    pauseUsage = window === "usage";
    let passReturned = false;
    const pass = f.attempt().then((turn) => {
        passReturned = true;
        return turn;
    });
    let disposed = false;
    let shutdown: Promise<void> | undefined;
    let nextStep: ReturnType<typeof spyOnNextStep> | undefined;
    try {
        await atGate(barrier.entered, pass);
        shutdown = f.disposeHook().then(() => {
            disposed = true;
        });
        const pool = await atGate(drain.started, shutdown);
        if (expire) {
            jest.advanceTimersByTime(999);
            await new Promise<void>((resolve) => setImmediate(resolve));
            expect(disposed).toBe(false);
            jest.advanceTimersByTime(1);
            await new Promise<void>((resolve) => setImmediate(resolve));
            expect(disposed).toBe(true);
            expect(passReturned).toBe(false);
        }
        if (expire && !compactionOff) nextStep = spyOnNextStep(f, window);
        barrier.release();
        const turn = await pass;
        expect(pool.isClosed()).toBe(true);
        if (expire && !compactionOff) {
            expect(nextStep).not.toHaveBeenCalled();
            expectReload(turn.error);
            expect(interrupt).toHaveBeenCalledWith({ sessionID: f.session });
            expect(notice).toHaveBeenCalledWith(
                "toast",
                { message: reloadMessage, variant: "error" },
                f.session,
            );
            expect(turn.logs.some((line) => line.includes(reloadMessage))).toBe(true);
        } else {
            expect(turn.error).toBeUndefined();
            expect(interrupt).not.toHaveBeenCalled();
            expect(turn.draft.messages.some((message) => message.id === HEAD_IDS[0])).toBe(true);
            for (const row of [f.rows[0]!, f.rows.at(-1)!])
                expect(JSON.stringify(turn.draft.messages)).toContain(row.text.trim());
        }
    } finally {
        barrier.release();
        await pass;
        jest.advanceTimersByTime(1000);
        await shutdown;
        jest.useRealTimers();
        notice.mockRestore();
        nextStep?.mockRestore();
        interrupt.mockRestore();
        drain.restore();
        seam?.mockRestore();
        await f.cleanup();
    }
}

for (const window of ["usage", "rebase", "system prompt", "tokenizer", "session lookup"] as const) {
    test(`context serves history during reload at ${window}`, () => pausedContext(window));
    test(`expired context stops before the next step after ${window}`, () =>
        pausedContext(window, true));
}

test("compaction off can finish during reload", () => pausedContext("rebase", false, true));

test("compaction off still serves after the pool drain expires", () =>
    pausedContext("rebase", true, true));

test("context started during disposal refuses before opening a reader", async () => {
    const f = await oc2ContextFixture(1072, { area });
    const barrier = gate();
    const original = V2StoreReaderPool.prototype.closeWhenIdle;
    const drain = spyOn(V2StoreReaderPool.prototype, "closeWhenIdle").mockImplementation(
        async function (this: V2StoreReaderPool, timeoutMs) {
            await barrier.pause();
            return original.call(this, timeoutMs);
        },
    );
    const open = spyOn(V2StoreReaderPool.prototype, "open");
    const shutdown = f.disposeHook();
    try {
        await atGate(barrier.entered, shutdown);
        const turn = await f.attempt();
        expect(open).not.toHaveBeenCalled();
        expectReload(turn.error);
    } finally {
        barrier.release();
        await shutdown;
        open.mockRestore();
        drain.mockRestore();
        await f.cleanup();
    }
});

test("a refused pool hold uses the same reload refusal before opening a reader", async () => {
    const f = await oc2ContextFixture(1073, { area });
    const original = V2StoreReaderPool.prototype.open;
    let pool: V2StoreReaderPool | undefined;
    const open = spyOn(V2StoreReaderPool.prototype, "open").mockImplementation(function (
        this: V2StoreReaderPool,
        path,
    ) {
        pool = this;
        return original.call(this, path);
    });
    let release: (() => void) | undefined;
    const notice = spyOn(notifications, "pushNotification");
    try {
        await f.pass();
        if (!pool) throw new Error("The first context pass did not open the pool");
        release = pool.hold();
        pool.close();
        expect(pool.isClosed()).toBe(false);
        open.mockClear();
        const turn = await f.attempt();
        expect(open).not.toHaveBeenCalled();
        expectReload(turn.error);
        expect(notice).toHaveBeenCalledWith(
            "toast",
            { message: reloadMessage, variant: "error" },
            f.session,
        );
        expect(turn.logs.some((line) => line.includes(reloadMessage))).toBe(true);
    } finally {
        release?.();
        notice.mockRestore();
        open.mockRestore();
        await f.cleanup();
    }
});

test("compaction after disposal refuses without opening a reader", async () => {
    const f = await oc2ContextFixture(1074, { area });
    const open = spyOn(V2StoreReaderPool.prototype, "open");
    const interrupt = spyOn(f.hostSession, "interrupt");
    try {
        await f.disposeHook();
        const error = await f.prepareCompaction().catch((cause: unknown) => cause);
        expect(open).not.toHaveBeenCalled();
        expect(interrupt).toHaveBeenCalledWith({ sessionID: f.session });
        expectReload(error);
    } finally {
        interrupt.mockRestore();
        open.mockRestore();
        await f.cleanup();
    }
});

function pauseStorageProbe(barrier: Gate) {
    const original = storageGate.createV2StorageGate;
    let armed = false;
    const storage = spyOn(storageGate, "createV2StorageGate").mockImplementationOnce((options) => {
        const real = original(options);
        return {
            ...real,
            probe: async () => {
                if (armed) await barrier.pause();
                return real.probe();
            },
        };
    });
    return {
        arm: () => {
            armed = true;
        },
        restore: () => storage.mockRestore(),
    };
}

test("compaction holds the pool while waiting for storage", async () => {
    const barrier = gate();
    const storage = pauseStorageProbe(barrier);
    const f = await oc2ContextFixture(1075, { area });
    const drain = watchPoolDrain();
    jest.useFakeTimers({ doNotFake: ["Date", "setImmediate"] });
    storage.arm();
    const pass = f.prepareCompaction();
    let shutdown: Promise<void> | undefined;
    try {
        await atGate(barrier.entered, pass);
        shutdown = f.disposeHook();
        const pool = await atGate(drain.started, shutdown);
        expect(pool.isClosed()).toBe(false);
        barrier.release();
        expect(await pass).toHaveProperty("summary");
        expect(pool.isClosed()).toBe(true);
    } finally {
        barrier.release();
        await Promise.allSettled([pass]);
        jest.advanceTimersByTime(1000);
        await shutdown;
        jest.useRealTimers();
        drain.restore();
        storage.restore();
        await f.cleanup();
    }
});

async function expectExpiredPass(f: Oc2ContextFixture, barrier: Gate, run: () => Promise<unknown>) {
    const drain = watchPoolDrain();
    const interrupt = spyOn(f.hostSession, "interrupt");
    const notice = spyOn(notifications, "pushNotification");
    jest.useFakeTimers({ doNotFake: ["Date", "setImmediate"] });
    const pass = run().catch((error: unknown) => error);
    let shutdown: Promise<void> | undefined;
    try {
        await atGate(barrier.entered, pass);
        shutdown = f.disposeHook();
        const pool = await atGate(drain.started, shutdown);
        jest.advanceTimersByTime(1000);
        await shutdown;
        expect(pool.isClosed()).toBe(false);
        barrier.release();
        expectReload(await pass);
        expect(interrupt).toHaveBeenCalledWith({ sessionID: f.session });
        expect(notice).toHaveBeenCalledWith(
            "toast",
            { message: reloadMessage, variant: "error" },
            f.session,
        );
        expect(f.sessionLogs().some((line) => line.includes(reloadMessage))).toBe(true);
        expect(pool.isClosed()).toBe(true);
    } finally {
        barrier.release();
        await pass;
        await shutdown;
        jest.useRealTimers();
        notice.mockRestore();
        interrupt.mockRestore();
        drain.restore();
    }
}

test("expired compaction stops before reading the watermark after the storage probe", async () => {
    const barrier = gate();
    const storage = pauseStorageProbe(barrier);
    const f = await oc2ContextFixture(1077, { area });
    const readWatermark = spyOn(V2StoreReader.prototype, "latestSequenceForIds");
    try {
        storage.arm();
        await expectExpiredPass(f, barrier, () => f.prepareCompaction());
        expect(readWatermark).not.toHaveBeenCalled();
    } finally {
        readWatermark.mockRestore();
        storage.restore();
        await f.cleanup();
    }
});

test("expired compaction does not return an admitted native fold", async () => {
    const f = await oc2ContextFixture(1078, { area });
    const barrier = gate();
    const original = NativeFoldReplay.prototype.supply;
    const supply = spyOn(NativeFoldReplay.prototype, "supply").mockImplementationOnce(
        async function (this: NativeFoldReplay, args) {
            const admitted = await original.call(this, args);
            if (admitted) await barrier.pause();
            return admitted;
        },
    );
    try {
        f.compartment(4);
        await f.pass();
        await expectExpiredPass(f, barrier, () => f.nativeFold(3));
    } finally {
        supply.mockRestore();
        await f.cleanup();
    }
});

test("expired compaction does not return the fallback fold", async () => {
    const f = await oc2ContextFixture(1079, { area });
    const barrier = gate();
    const original = FoldOwner.prototype.supply;
    const supply = spyOn(FoldOwner.prototype, "supply").mockImplementationOnce(async function (
        this: FoldOwner,
        args,
    ) {
        const fold = await original.call(this, args);
        await barrier.pause();
        return fold;
    });
    try {
        await expectExpiredPass(f, barrier, () => f.prepareCompaction());
    } finally {
        supply.mockRestore();
        await f.cleanup();
    }
});

test("expired context refuses after the post-run admission commit", async () => {
    const f = await oc2ContextFixture(1080, { area });
    const barrier = gate();
    const original = NativeFoldReplay.prototype.commitEditedAdmission;
    const commit = spyOn(
        NativeFoldReplay.prototype,
        "commitEditedAdmission",
    ).mockImplementationOnce(async function (this: NativeFoldReplay, sessionID) {
        const stored = await original.call(this, sessionID);
        await barrier.pause();
        return stored;
    });
    try {
        await expectExpiredPass(f, barrier, async () => (await f.attempt()).error);
    } finally {
        commit.mockRestore();
        await f.cleanup();
    }
});

test("expired context reports reload when tokenizer preload throws", async () => {
    const f = await oc2ContextFixture(1081, { area });
    const barrier = gate();
    const preload = spyOn(tokenizer, "preloadTokenizer").mockImplementationOnce(async () => {
        await barrier.pause();
        throw new Error("Tokenizer preload failed");
    });
    try {
        await expectExpiredPass(f, barrier, async () => (await f.attempt()).error);
    } finally {
        preload.mockRestore();
        await f.cleanup();
    }
});

const marker =
    "mc:hidden:11111111-1111-4111-8111-111111111111:22222222-2222-4222-8222-222222222222";
const hiddenPrompt = "calibrated prompt";
const child = "ses-reload-child";

async function withDisposingHiddenChild(run: (f: Oc2ContextFixture) => Promise<void>) {
    const f = await oc2ContextFixture(1076, { area });
    const apply = HiddenChildHook.prototype.apply;
    const hook = spyOn(HiddenChildHook.prototype, "apply").mockImplementationOnce(function (
        this: HiddenChildHook,
        draft,
    ) {
        this.registerAttempt(marker, {
            childSessionId: child,
            identity: {
                parentSessionId: f.session,
                directory: process.env.XDG_DATA_HOME!,
                agent: "historian",
                kind: "historian",
                system: "system",
                timeoutMs: 1000,
            },
            request: { body: { parts: [{ type: "text", text: hiddenPrompt }] } },
            shaped: false,
        });
        return apply.call(this, draft);
    });
    const barrier = gate();
    const original = V2StoreReaderPool.prototype.closeWhenIdle;
    const drain = spyOn(V2StoreReaderPool.prototype, "closeWhenIdle").mockImplementation(
        async function (this: V2StoreReaderPool, timeoutMs) {
            const release = this.hold();
            this.close();
            try {
                await barrier.pause();
            } finally {
                release();
            }
            return original.call(this, timeoutMs);
        },
    );
    let shutdown: Promise<void> | undefined;
    try {
        await f.pass();
        shutdown = f.disposeHook();
        await atGate(barrier.entered, shutdown);
        await run(f);
    } finally {
        barrier.release();
        await shutdown;
        drain.mockRestore();
        hook.mockRestore();
        await f.cleanup();
    }
}

function hiddenDraft(draft: SessionContext) {
    draft.sessionID = child;
    draft.agent = "historian";
    draft.messages = [{ role: "user", content: [{ type: "text", text: marker }] }];
}

test("an owned hidden context pass keeps its calibrated prompt during disposal", () =>
    withDisposingHiddenChild(async (f) => {
        const turn = await f.attempt(hiddenDraft);
        expect(turn.error).toBeUndefined();
        expect(turn.draft.messages[0]?.content).toEqual([{ type: "text", text: hiddenPrompt }]);
    }));

test("an owned hidden compaction keeps its run marker during disposal", () =>
    withDisposingHiddenChild(async (f) => {
        expect(await f.prepareCompaction(hiddenDraft)).toHaveProperty("summary", marker);
    }));
