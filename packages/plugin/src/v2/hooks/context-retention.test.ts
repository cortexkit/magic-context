import { expect, jest, spyOn, test } from "bun:test";
import {
    ProviderRefusalCounts,
    snapshotRefusalHistory,
} from "../../hooks/magic-context/provider-refusal-count";
import { type Oc2ContextFixture, oc2ContextFixture, prose } from "./__tests__/oc2-context.fixture";
import { readOpenCode2RefusalMessage } from "./http-refusal-count";

type HostEvent = { type: string; data: Record<string, unknown> };

/** Host events delivered to the plugin's event subscription, one at a time. */
function hostEvents() {
    const queue: { event: HostEvent; acknowledged: () => void }[] = [];
    let wake: (() => void) | undefined;
    return {
        emit(event: HostEvent) {
            return new Promise<void>((acknowledged) => {
                queue.push({ event, acknowledged });
                wake?.();
            });
        },
        async *stream({ signal }: { signal: AbortSignal }) {
            while (!signal.aborted) {
                const next = queue.shift();
                if (next) {
                    yield next.event;
                    next.acknowledged();
                } else {
                    await new Promise<void>((resolve) => {
                        wake = () => resolve();
                        signal.addEventListener("abort", wake, { once: true });
                    });
                    if (wake) signal.removeEventListener("abort", wake);
                    wake = undefined;
                }
            }
        },
    };
}

// What the plugin keeps of a request while it is in flight (the frozen draft for a
// refusal count, the request clone, the raw input snapshot) is released when that
// request has its outcome, on every way an outcome can arrive. A registered hook
// must not keep an idle session's last request alive.
type Outcome = "http-200" | "step-ended" | "abort";
let assistant = 0;

async function observeRequest(
    fixture: Oc2ContextFixture,
    events: ReturnType<typeof hostEvents>,
    outcome: Outcome,
) {
    const { draft, logs } = await fixture.pass();
    expect(logs.some((line) => line.includes("transform completed"))).toBe(true);
    if (outcome === "http-200") await fixture.httpReply(draft, 200);
    else if (outcome === "abort") await fixture.httpAbort(draft);
    // A transport without the HTTP hooks (OpenAI's WebSocket) reports only the step.
    else
        await events.emit({
            type: "session.step.ended",
            data: { sessionID: draft.sessionID, assistantMessageID: `assistant-${++assistant}` },
        });
    return new WeakRef(draft.messages);
}

async function collect() {
    // A WeakRef target is kept alive until the current JavaScript job finishes.
    // Collect on later event-loop ticks without reading the targets between rounds.
    for (let round = 0; round < 6; round++) {
        await new Promise<void>((resolve) => setImmediate(resolve));
        Bun.gc(true);
    }
}

async function requestArraysReleased(outcome: Outcome) {
    const events = hostEvents();
    const fixture = await oc2ContextFixture(800, {
        area: "issue-800",
        temporal: false,
        eventStream: events.stream,
    });
    try {
        for (const row of fixture.rows) row.text += prose.repeat(512);
        fixture.respond();
        const first = await observeRequest(fixture, events, outcome);
        fixture.respond();
        fixture.user("Continue the review.", 1000);
        const second = await observeRequest(fixture, events, outcome);
        await collect();
        return { first: first.deref() === undefined, second: second.deref() === undefined };
    } finally {
        await fixture.cleanup();
    }
}

test.each<Outcome>([
    "http-200",
    "step-ended",
    "abort",
])("releases large context message arrays after each request's outcome (%s) while the hook stays registered", async (outcome) => {
    // A failing heap snapshot showed only an internal runtime root to a completed
    // pass result, with no JavaScript holder. Use independent fresh fixtures rather
    // than retrying collection of the same arrays when the collector keeps one alive.
    // A hook retaining the latest request past its outcome fails every attempt: its
    // second array is checked before cleanup or any later hook pass could replace it.
    let released = { first: false, second: false };
    for (let attempt = 0; attempt < 3; attempt++) {
        released = await requestArraysReleased(outcome);
        if (released.first && released.second) break;
    }
    expect(released.first).toBe(true);
    expect(released.second).toBe(true);
}, 60000);

test("a pass Magic Context refuses before sending releases its input after the execution-end grace period", async () => {
    // The host's input of a refused pass is also referenced elsewhere until the next
    // pass, so a weak reference cannot isolate what this feature keeps. Read the
    // feature's own tracker instead, as the context hook created it.
    let tracker: ProviderRefusalCounts | undefined;
    const begin = ProviderRefusalCounts.prototype.begin;
    const spy = spyOn(ProviderRefusalCounts.prototype, "begin").mockImplementation(function (
        this: ProviderRefusalCounts,
        ...args: Parameters<ProviderRefusalCounts["begin"]>
    ) {
        tracker = this;
        return begin.apply(this, args);
    });
    const events = hostEvents();
    const fixture = await oc2ContextFixture(801, {
        area: "issue-800",
        temporal: false,
        cacheTtl: "never",
        instructions: false,
        limit: { context: 30_000, input: 30_000 },
        eventStream: events.stream,
    });
    try {
        fixture.user(" the".repeat(40_000), 1000);
        const outcome = await fixture.pass().then(
            () => "sent",
            () => "refused",
        );
        expect(outcome).toBe("refused");
        expect(tracker?.retainsHistorySnapshot(fixture.session)).toBe(true);
        jest.useFakeTimers({ doNotFake: ["setImmediate"] });
        await events.emit({
            type: "session.execution.failed",
            data: { sessionID: fixture.session },
        });
        expect(tracker?.retainsHistorySnapshot(fixture.session)).toBe(true);
        jest.advanceTimersByTime(5_100);
        expect(tracker?.retainsHistorySnapshot(fixture.session)).toBe(false);
    } finally {
        jest.useRealTimers();
        spy.mockRestore();
        await fixture.cleanup();
    }
}, 60000);

test.each([
    "refusal arrives first",
    "grace expires first",
    "a new pass starts first",
] as const)("OpenCode 2 execution ends while the error body is still being read: %s", async (order) => {
    const events = hostEvents();
    const fixture = await oc2ContextFixture(802, {
        area: "issue-800",
        temporal: false,
        instructions: false,
        eventStream: events.stream,
    });
    let tracker: ProviderRefusalCounts | undefined;
    const begin = ProviderRefusalCounts.prototype.begin;
    const beginSpy = spyOn(ProviderRefusalCounts.prototype, "begin").mockImplementation(function (
        this: ProviderRefusalCounts,
        ...args: Parameters<ProviderRefusalCounts["begin"]>
    ) {
        tracker = this;
        return begin.apply(this, args);
    });
    const error = "input (90000 tokens) is longer than the model's context length (50000)";
    const reading = Promise.withResolvers<void>();
    const completeRead = Promise.withResolvers<void>();
    const requestClone = Request.prototype.clone;
    let requestCopy: Request | undefined;
    const requestSpy = spyOn(Request.prototype, "clone").mockImplementation(function (
        this: Request,
    ) {
        requestCopy = requestClone.call(this);
        return requestCopy;
    });
    const clone = Response.prototype.clone;
    const cloneSpy = spyOn(Response.prototype, "clone").mockImplementation(function (
        this: Response,
    ) {
        const copy = clone.call(this);
        const text = copy.text.bind(copy);
        copy.text = async () => {
            reading.resolve();
            await completeRead.promise;
            return text();
        };
        return copy;
    });
    try {
        const first = await fixture.pass();
        const reply = fixture.httpReply(first.draft, 400, error);
        await reading.promise;
        try {
            jest.useFakeTimers({ doNotFake: ["setImmediate"] });
            // The failed assistant row has not reached the store; only the HTTP
            // hook can associate this refusal with the request it counted.
            await events.emit({
                type: "session.execution.failed",
                data: { sessionID: fixture.session },
            });
            expect(requestCopy?.bodyUsed).toBe(false);
            if (order === "grace expires first") {
                jest.advanceTimersByTime(5_100);
                expect(requestCopy?.bodyUsed).toBe(true);
            }
            if (order === "a new pass starts first") {
                jest.useRealTimers();
                await fixture.pass();
                expect(requestCopy?.bodyUsed).toBe(true);
            }
        } finally {
            jest.useRealTimers();
            completeRead.resolve();
            await reply;
        }
        const retry = tracker!.begin(fixture.session);
        retry.observeHistory(snapshotRefusalHistory(first.input, readOpenCode2RefusalMessage));
        const tokens = retry.take(`${first.draft.model.providerID}/${first.draft.model.id}`);
        if (order === "refusal arrives first") expect(tokens).toBeGreaterThan(0);
        else expect(tokens).toBeUndefined();
    } finally {
        requestSpy.mockRestore();
        cloneSpy.mockRestore();
        beginSpy.mockRestore();
        await fixture.cleanup();
    }
}, 60_000);
