import { afterEach, expect, jest, spyOn, test } from "bun:test";
import {
    __resetToolDefinitionMeasurements,
    recordToolDefinition,
} from "../features/magic-context/tool-definition-tokens";
import * as wireCount from "../hooks/magic-context/final-wire-token-estimate";
import {
    type ProviderRefusalCounts,
    type ProviderRefusalPass,
    readOpenCodeRefusalMessage,
    snapshotRefusalHistory,
} from "../hooks/magic-context/provider-refusal-count";
import { preloadTokenizer } from "../hooks/magic-context/read-session-formatting";
import { OpenCode1RefusalCounts } from "./provider-refusal-v1";

// A count is used only by a pass that shows the refused request's messages again.
// Every pass here sees the same one-message history unless a test says otherwise.
const HISTORY = snapshotRefusalHistory(
    [{ info: { role: "user" }, parts: [{ type: "text", text: "Inspect the reports." }] }],
    readOpenCodeRefusalMessage,
);

function begin(
    counts: ProviderRefusalCounts,
    ...args: Parameters<ProviderRefusalCounts["begin"]>
): ProviderRefusalPass {
    const pass = counts.begin(...args);
    pass.observeHistory(HISTORY);
    return pass;
}

const sessionID = "oc1-refusal";
const provider = "litellm";
const model = "counted-model";
const route = `${provider}/${model}`;
const system = ["Do not use the network."];

afterEach(__resetToolDefinitionMeasurements);

function offerTool(description: string): void {
    recordToolDefinition(provider, model, "default", "read", description, {}, sessionID);
}

const sizeError = {
    name: "APICallError",
    data: {
        statusCode: 400,
        message: "input (485974 tokens) is longer than the model's context length (262144)",
    },
};

function fail(
    counts: OpenCode1RefusalCounts,
    id = "failed-message",
    error: unknown = sizeError,
): void {
    counts.observeEvent("message.updated", {
        info: {
            sessionID,
            id,
            role: "assistant",
            providerID: provider,
            modelID: model,
            error,
        },
    });
}

test("OpenCode 1 freezes tools and system at preparation, before a provider refusal", async () => {
    await preloadTokenizer();
    const counts = new OpenCode1RefusalCounts();
    offerTool(" the".repeat(1_500));
    counts.captureMessages(begin(counts, sessionID), []);
    const prompt = [" the".repeat(2_000)];
    counts.captureEnvelope(sessionID, provider, model, "default", prompt);
    prompt[0] = "Changed system prompt ".repeat(900);
    offerTool("Changed tool description ".repeat(900));
    fail(counts);
    const measured = begin(counts, sessionID).take(route);
    expect(measured).toBeGreaterThan(3_400);
    expect(measured).toBeLessThan(3_700);
});

test("OpenCode 1 measures message text only after the refusal and only once", () => {
    const counts = new OpenCode1RefusalCounts();
    const countMessage = spyOn(wireCount, "estimateRefusedMessageTokens");
    try {
        offerTool("Read a file");
        counts.captureMessages(begin(counts, sessionID), [
            {
                info: { id: "user", role: "user", sessionID },
                parts: [{ type: "text", text: "Read the file" }],
            },
        ]);
        counts.captureEnvelope(sessionID, provider, model, "default", system);
        expect(countMessage).not.toHaveBeenCalled();
        fail(counts);
        fail(counts);
        expect(countMessage).toHaveBeenCalledTimes(1);
    } finally {
        countMessage.mockRestore();
    }
});

test("OpenCode 1 cannot use a count if its tool definitions were not measured", () => {
    const counts = new OpenCode1RefusalCounts();
    counts.captureMessages(begin(counts, sessionID), []);
    counts.captureEnvelope(sessionID, provider, model, "default", system);
    fail(counts);
    expect(begin(counts, sessionID).take(route)).toBeUndefined();
});

test("OpenCode 1 cannot use a count if its system text was not measured", () => {
    const counts = new OpenCode1RefusalCounts();
    offerTool("Read a file");
    counts.captureMessages(begin(counts, sessionID), []);
    counts.captureEnvelope(sessionID, provider, model, "default", []);
    fail(counts);
    expect(begin(counts, sessionID).take(route)).toBeUndefined();
});

test("another OpenCode 1 session's chat route cannot replace the main session's envelope", () => {
    const counts = new OpenCode1RefusalCounts();
    offerTool("Read a file");
    counts.recordChatRoute(sessionID, provider, model, "default");
    counts.captureMessages(begin(counts, sessionID), []);
    counts.recordChatRoute("child", provider, model, "historian");
    counts.captureSessionEnvelope(sessionID, provider, model, system);
    fail(counts);
    expect(begin(counts, sessionID).take(route)).toBeGreaterThan(0);
});

test("changing the model away and back invalidates OpenCode 1 refusal evidence", () => {
    const counts = new OpenCode1RefusalCounts();
    counts.recordChatRoute(sessionID, provider, model, "default");
    begin(counts, sessionID).save(route, 900);
    fail(counts);
    counts.recordChatRoute(sessionID, provider, "different-model", "default");
    counts.recordChatRoute(sessionID, provider, model, "default");
    expect(begin(counts, sessionID).take(route)).toBeUndefined();
});

test("OpenCode 1 deduplicates error updates for the same failed assistant message", () => {
    const counts = new OpenCode1RefusalCounts();
    begin(counts, sessionID).save(route, 900);
    fail(counts);
    const retry = begin(counts, sessionID);
    expect(retry.take(route)).toBe(900);
    retry.save(route, 800);
    fail(counts);
    expect(begin(counts, sessionID).take(route)).toBeUndefined();
});

test("a delayed model-less session error cannot arm the replacement OpenCode 1 pass", () => {
    const counts = new OpenCode1RefusalCounts();
    begin(counts, sessionID).save(route, 900);
    begin(counts, sessionID).save(route, 800);
    counts.observeEvent("session.error", { sessionID, error: sizeError });
    expect(begin(counts, sessionID).take(route)).toBeUndefined();
});

test("an accepted OpenCode 1 request clears an earlier refusal and prepared count", () => {
    const counts = new OpenCode1RefusalCounts();
    begin(counts, sessionID).save(route, 900);
    fail(counts);
    counts.observeEvent("message.updated", {
        info: {
            sessionID,
            id: "accepted",
            role: "assistant",
            providerID: provider,
            modelID: model,
            finish: "stop",
        },
    });
    expect(counts.latest(sessionID)).toBeUndefined();
    fail(counts, "another-error");
    expect(begin(counts, sessionID).take(route)).toBeUndefined();
});

test.each([
    "session.compacted",
    "message.removed",
])("OpenCode 1 clears refusal evidence on %s", (event) => {
    const counts = new OpenCode1RefusalCounts();
    begin(counts, sessionID).save(route, 900);
    fail(counts);
    counts.observeEvent(event, { sessionID, messageID: "removed" });
    expect(begin(counts, sessionID).take(route)).toBeUndefined();
});

test("OpenCode 1 keeps the failed reply's count when error, idle and message.updated arrive in one tick", () => {
    const counts = new OpenCode1RefusalCounts();
    begin(counts, sessionID).freeze(route, () => 900);
    counts.observeEvent("session.error", { sessionID, error: sizeError });
    counts.observeEvent("session.idle", { sessionID });
    fail(counts);
    expect(begin(counts, sessionID).take(route)).toBe(900);
});

test("OpenCode 1 does not arm on a host overflow label wrapping a tool array limit", () => {
    const counts = new OpenCode1RefusalCounts();
    begin(counts, sessionID).save(route, 900);
    fail(counts, "tools-limit", {
        name: "ContextOverflowError",
        data: { message: "tools: array length 130 exceeds the limit of 128" },
    });
    expect(begin(counts, sessionID).take(route)).toBeUndefined();
});

test("OpenCode 1 still arms on a host overflow label wrapping the LiteLLM size refusal", () => {
    const counts = new OpenCode1RefusalCounts();
    begin(counts, sessionID).save(route, 900);
    fail(counts, "litellm-refusal", {
        name: "ContextOverflowError",
        data: { message: sizeError.data.message },
    });
    expect(begin(counts, sessionID).take(route)).toBe(900);
});

test("OpenCode 1 releases its last request five seconds after idle, and keeps a pending count", () => {
    const counts = new OpenCode1RefusalCounts();
    offerTool("Read a file");
    const failed = begin(counts, sessionID);
    counts.captureMessages(failed, []);
    counts.captureEnvelope(sessionID, provider, model, "default", system);
    expect(counts.retainsFrozenDraft(sessionID)).toBe(true);
    jest.useFakeTimers();
    try {
        counts.observeEvent("session.idle", { sessionID });
        jest.advanceTimersByTime(4_900);
        expect(counts.retainsHistorySnapshot(sessionID)).toBe(true);
        expect(counts.retainsFrozenDraft(sessionID)).toBe(true);
        jest.advanceTimersByTime(200);
        expect(counts.retainsHistorySnapshot(sessionID)).toBe(false);
        expect(counts.retainsFrozenDraft(sessionID)).toBe(false);
        fail(counts, "expired-message");
        expect(begin(counts, sessionID).take(route)).toBeUndefined();

        const refused = begin(counts, sessionID);
        counts.captureMessages(refused, []);
        counts.captureEnvelope(sessionID, provider, model, "default", system);
        counts.observeEvent("session.idle", { sessionID });
        jest.advanceTimersByTime(4_900);
        fail(counts, "refused-message");
        jest.advanceTimersByTime(200);
        expect(counts.retainsHistorySnapshot(sessionID)).toBe(false);
        expect(counts.retainsFrozenDraft(sessionID)).toBe(false);
        expect(begin(counts, sessionID).take(route)).toBeGreaterThan(0);
    } finally {
        jest.useRealTimers();
    }
});

test("OpenCode 1 does not keep messages waiting for an envelope past the idle grace period", () => {
    const counts = new OpenCode1RefusalCounts();
    offerTool("Read a file");
    counts.captureMessages(begin(counts, sessionID), []);
    jest.useFakeTimers();
    try {
        counts.observeEvent("session.idle", { sessionID });
        jest.advanceTimersByTime(5_100);
        // The system hook after the grace period finds nothing left to freeze.
        counts.captureEnvelope(sessionID, provider, model, "default", system);
        expect(counts.retainsFrozenDraft(sessionID)).toBe(false);
    } finally {
        jest.useRealTimers();
    }
});

test.each([
    "acceptance",
    "session end",
])("OpenCode 1 %s cancels the grace timer and releases the request immediately", (outcome) => {
    const counts = new OpenCode1RefusalCounts();
    begin(counts, sessionID).freeze(route, () => 900);
    const schedule = spyOn(globalThis, "setTimeout");
    const cancel = spyOn(globalThis, "clearTimeout");
    try {
        counts.observeEvent("session.idle", { sessionID });
        const timer = schedule.mock.results[0]!.value;
        if (outcome === "session end") counts.removeSession(sessionID);
        else
            counts.observeEvent("message.updated", {
                info: { sessionID, id: "accepted", role: "assistant", finish: "stop" },
            });
        expect(cancel).toHaveBeenCalledWith(timer);
        expect(counts.retainsHistorySnapshot(sessionID)).toBe(false);
        expect(counts.retainsFrozenDraft(sessionID)).toBe(false);
        fail(counts);
        expect(begin(counts, sessionID).take(route)).toBeUndefined();
    } finally {
        schedule.mockRestore();
        cancel.mockRestore();
        counts.removeSession(sessionID);
    }
});
