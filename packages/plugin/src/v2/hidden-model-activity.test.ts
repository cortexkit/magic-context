import { expect, test } from "bun:test";
import { HiddenModelActivity } from "./hidden-model-activity";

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
    const retried = Promise.withResolvers<void>();
    const output = Promise.withResolvers<void>();
    const subscriptions: Array<{ signal: AbortSignal; types?: readonly string[] }> = [];
    const activity = new HiddenModelActivity({
        async *subscribe(options) {
            subscriptions.push(options);
            if (subscriptions.length === 1) throw new Error("fixture stream disconnect");
            retried.resolve();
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
    const stopSecond = activity.watch("second", output.resolve);
    try {
        expect(subscriptions).toHaveLength(1);
        expect(subscriptions[0]?.types).toHaveLength(6);
        await retried.promise;
        expect(subscriptions).toHaveLength(2);
        expect(subscriptions[1]?.types).toBe(subscriptions[0]?.types);
        await output.promise;
        stopFirst();
        expect(subscriptions[1]?.signal.aborted).toBe(false);
        stopSecond();
        expect(subscriptions[1]?.signal.aborted).toBe(true);
    } finally {
        stopFirst();
        stopSecond();
    }
});
