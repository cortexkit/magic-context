import { expect, spyOn, test } from "bun:test";
import * as timers from "node:timers/promises";
import * as logger from "../shared/logger";
import { HiddenModelActivity } from "./hidden-model-activity";

function flushStream() {
    return new Promise<void>((done) => setImmediate(done));
}

function retryClock() {
    let time = 0;
    const pending = new Map<() => void, number>();
    const delays: number[] = [];
    const now = spyOn(Date, "now").mockImplementation(() => time);
    const jitter = spyOn(Math, "random").mockReturnValue(0);
    const wait = spyOn(timers, "setTimeout").mockImplementation(
        <T>(ms = 0, value?: T, options?: { signal?: AbortSignal }): Promise<T> => {
            const signal = options?.signal;
            delays.push(ms);
            return new Promise<T>((resolve, reject) => {
                const abort = () => {
                    pending.delete(finish);
                    reject(new Error("retry aborted"));
                };
                const finish = () => {
                    pending.delete(finish);
                    signal?.removeEventListener("abort", abort);
                    resolve(value as T);
                };
                pending.set(finish, time + ms);
                signal?.addEventListener("abort", abort, { once: true });
                if (signal?.aborted) abort();
            });
        },
    );
    return {
        delays,
        async advance(ms: number) {
            time += ms;
            for (const [finish, at] of [...pending]) if (at <= time) finish();
            await flushStream();
        },
        restore() {
            wait.mockRestore();
            jitter.mockRestore();
            now.mockRestore();
        },
    };
}

test("OpenCode 2 output events are child-scoped and watchers are removed after an attempt", () => {
    const activity = new HiddenModelActivity({
        async *subscribe({ signal }) {
            if (!signal.aborted)
                await new Promise<void>((done) =>
                    signal.addEventListener("abort", () => done(), { once: true }),
                );
        },
    });
    let received = 0;
    const stop = activity.watch("child", () => received++);
    for (const type of [
        "session.execution.started",
        "session.text.started",
        "session.reasoning.started",
        "session.error",
    ]) {
        activity.observe({ type, data: { sessionID: "child" } });
    }
    activity.observe({ type: "session.text.delta", data: { sessionID: "foreign", delta: "x" } });
    activity.observe({ type: "session.text.delta", data: { sessionID: "child", delta: "" } });
    activity.observe({ type: "unrelated.delta", data: { sessionID: "child", delta: "ignored" } });
    expect(received).toBe(0);
    for (const type of [
        "session.text.delta",
        "session.reasoning.delta",
        "session.tool.input.delta",
    ]) {
        activity.observe({ type, data: { sessionID: "child", delta: "x" } });
    }
    activity.observe({
        type: "session.tool.input.started",
        data: { sessionID: "child", name: "read" },
    });
    for (const type of ["session.text.ended", "session.reasoning.ended"]) {
        activity.observe({ type, data: { sessionID: "child", text: "x" } });
    }
    expect(received).toBe(6);
    stop();
    activity.observe({ type: "session.text.delta", data: { sessionID: "child", delta: "late" } });
    expect(received).toBe(6);
});

test("starts pulling in watch, retries a failed stream with a watcher, and aborts on the last stop", async () => {
    const clock = retryClock();
    let output = 0;
    const subscriptions: Array<{ signal: AbortSignal; types?: readonly string[] }> = [];
    const activity = new HiddenModelActivity({
        async *subscribe(options) {
            subscriptions.push(options);
            if (subscriptions.length === 1) throw new Error("fixture stream disconnect");
            yield {
                type: "session.text.delta",
                data: { sessionID: "second", delta: "first output" },
            };
            if (!options.signal.aborted)
                await new Promise<void>((done) =>
                    options.signal.addEventListener("abort", () => done(), { once: true }),
                );
        },
    });
    expect(subscriptions).toHaveLength(0);
    const stopFirst = activity.watch("first", () => {
        throw new Error("foreign output");
    });
    const stopSecond = activity.watch("second", () => output++);
    try {
        expect(subscriptions).toHaveLength(1);
        expect(subscriptions[0]?.types).toHaveLength(6);
        await flushStream();
        await clock.advance(125);
        expect(subscriptions).toHaveLength(2);
        expect(subscriptions[1]?.types).toBe(subscriptions[0]?.types);
        expect(output).toBe(1);
        stopFirst();
        expect(subscriptions[1]?.signal.aborted).toBe(false);
        stopSecond();
        expect(subscriptions[1]?.signal.aborted).toBe(true);
    } finally {
        stopFirst();
        stopSecond();
        clock.restore();
    }
});

test("failed output streams wait before reconnecting and a stable stream resets the backoff", async () => {
    const clock = retryClock();
    const stable = Promise.withResolvers<void>();
    let opens = 0;
    const activity = new HiddenModelActivity({
        async *subscribe({ signal }) {
            opens++;
            if (opens < 3) throw new Error("fixture disconnect");
            if (opens === 3) await stable.promise;
            if (!signal.aborted)
                await new Promise<void>((done) =>
                    signal.addEventListener("abort", () => done(), { once: true }),
                );
        },
    });
    activity.watch("child", () => {});
    try {
        await flushStream();
        expect(opens).toBe(1);
        expect(clock.delays).toEqual([125]);
        await clock.advance(124);
        expect(opens).toBe(1);
        await clock.advance(1);
        expect(opens).toBe(2);
        expect(clock.delays).toEqual([125, 250]);
        await clock.advance(249);
        expect(opens).toBe(2);
        await clock.advance(1);
        expect(opens).toBe(3);
        await clock.advance(30_000);
        stable.reject(new Error("stable stream disconnected"));
        await flushStream();
        expect(clock.delays).toEqual([125, 250, 125]);
        await clock.advance(125);
        expect(opens).toBe(4);
    } finally {
        activity.dispose();
        stable.resolve();
        clock.restore();
    }
});

test("a failed output stream is logged once across reconnects", async () => {
    const clock = retryClock();
    const warn = spyOn(logger, "log").mockImplementation(() => {});
    const errors = [new Error("first disconnect"), new Error("second disconnect")];
    let opens = 0;
    const activity = new HiddenModelActivity({
        async *subscribe({ signal }) {
            const error = errors[opens++];
            if (error) throw error;
            if (!signal.aborted)
                await new Promise<void>((done) =>
                    signal.addEventListener("abort", () => done(), { once: true }),
                );
        },
    });
    activity.watch("child", () => {});
    try {
        await flushStream();
        await clock.advance(125);
        expect(opens).toBe(2);
        expect(warn.mock.calls).toEqual([
            [expect.stringContaining("hidden output subscription ended unexpectedly"), errors[0]],
        ]);
    } finally {
        activity.dispose();
        clock.restore();
        warn.mockRestore();
    }
});

test("reopens a normally ended output stream while a watcher remains", async () => {
    const clock = retryClock();
    let opens = 0;
    let marks = 0;
    const activity = new HiddenModelActivity({
        async *subscribe({ signal }) {
            if (++opens === 1) return;
            yield { type: "session.text.delta", data: { sessionID: "child", delta: "reply" } };
            if (!signal.aborted)
                await new Promise<void>((done) =>
                    signal.addEventListener("abort", () => done(), { once: true }),
                );
        },
    });
    activity.watch("child", () => marks++);
    try {
        await flushStream();
        expect(opens).toBe(1);
        await clock.advance(125);
        expect(opens).toBe(2);
        expect(marks).toBe(1);
    } finally {
        activity.dispose();
        clock.restore();
    }
});

test("disposing a live watcher ends its stream without logging a failure", async () => {
    const clock = retryClock();
    const warn = spyOn(logger, "log").mockImplementation(() => {});
    const signals: AbortSignal[] = [];
    let closed = 0;
    const activity = new HiddenModelActivity({
        async *subscribe({ signal }) {
            signals.push(signal);
            try {
                if (!signal.aborted)
                    await new Promise<void>((done) =>
                        signal.addEventListener("abort", () => done(), { once: true }),
                    );
            } finally {
                closed++;
            }
        },
    });
    const stop = activity.watch("child", () => {});
    try {
        activity.dispose();
        expect(signals[0]?.aborted).toBe(true);
        await flushStream();
        expect(closed).toBe(1);
        expect(clock.delays).toEqual([]);
        expect(warn.mock.calls).toEqual([]);
        activity.watch("late child", () => {});
        expect(signals).toHaveLength(1);
    } finally {
        stop();
        clock.restore();
        warn.mockRestore();
    }
});
