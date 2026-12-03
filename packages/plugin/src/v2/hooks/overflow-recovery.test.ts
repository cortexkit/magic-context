import { afterEach, expect, it, mock } from "bun:test";
import { rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
    closeDatabase,
    getOrCreateSessionMeta,
    openDatabase,
} from "../../features/magic-context/storage";
import { clearEmergencyRecovery } from "../../features/magic-context/storage-meta-persisted";
import {
    resolveContextWindowGeometry,
    resolveTrustedContextLimit,
} from "../../hooks/magic-context/event-resolvers";
import { clearModelsDevCache, refreshModelLimitsFromApi } from "../../shared/models-dev-cache";
import { registerNotificationSink } from "../../shared/rpc-notifications";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";
import { notifyV2ProviderOverflow, V2OverflowRecovery } from "./overflow-recovery";

it("the overflow hint requires a primary host row and closes the reader even when lookup fails", () => {
    const sessionID = "ses-v2-provider-overflow-notice";
    const toasts: unknown[] = [];
    const detach = registerNotificationSink({
        sessionId: sessionID,
        protocol: 2,
        send: (notice) => toasts.push(notice.payload.message),
    });
    const close = mock(() => {});
    try {
        for (const isSubagent of [
            () => true,
            () => null,
            () => {
                throw new Error("unreadable row");
            },
        ]) {
            notifyV2ProviderOverflow(sessionID, () => ({ isSubagent, close }));
        }
        notifyV2ProviderOverflow(sessionID, () => {
            throw new Error("unreadable store");
        });
        expect(toasts).toEqual([]);
        expect(close).toHaveBeenCalledTimes(3);
        notifyV2ProviderOverflow(sessionID, () => ({ isSubagent: () => false, close }));
        expect(close).toHaveBeenCalledTimes(4);
        expect(toasts).toEqual([
            "The provider rejected this request as too large. Send your message again; Magic Context makes room first.",
        ]);
    } finally {
        detach();
    }
});

const originalHome = process.env.XDG_DATA_HOME;
const roots: string[] = [];
afterEach(() => {
    closeDatabase();
    if (originalHome === undefined) delete process.env.XDG_DATA_HOME;
    else process.env.XDG_DATA_HOME = originalHome;
    for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true });
});

const model = { providerID: "openai", id: "mock-model" };
const error = {
    type: "provider.invalid-request",
    message: "context_length_exceeded: Your input exceeds the context window of this model",
    status: 200,
};
const numbered = {
    message:
        "This model's maximum context length is 100000 tokens. Please reduce the length of the messages.",
};
function setup(compactionOff = false) {
    const root = createTestTempDirFromPath(join(tmpdir(), "v2-overflow-recovery-"));
    roots.push(root);
    process.env.XDG_DATA_HOME = root;
    const db = openDatabase();
    if (!db) throw new Error("test database unavailable");
    const hidden = new Set<string>();
    const usage: number[] = [];
    const notified: string[] = [];
    const measured = mock((_sessionID: string, _modelKey: string) => {});
    const recovery = new V2OverflowRecovery({
        database: () => db,
        compactionOff,
        isHidden: (id) => hidden.has(id),
        onInputTokens: (_id, tokens) => usage.push(tokens),
        onOverflow: (id) => notified.push(id),
        onProviderRefused: measured,
    });
    getOrCreateSessionMeta(db, "ses");
    db.exec("CREATE TEMP TABLE arm_count (value INTEGER); INSERT INTO arm_count VALUES (0)");
    db.exec(
        "CREATE TEMP TRIGGER count_arms AFTER UPDATE OF needs_emergency_recovery ON session_meta WHEN NEW.needs_emergency_recovery = 1 BEGIN UPDATE arm_count SET value = value + 1; END",
    );
    const state = () =>
        db
            .prepare(
                "SELECT needs_emergency_recovery, detected_context_limit, detected_context_limit_model_key FROM session_meta WHERE session_id = 'ses'",
            )
            .get();
    const arms = () => (db.prepare("SELECT value FROM arm_count").get() as { value: number }).value;
    const begin = (assistantMessageID = "step", selected = model) =>
        recovery.begin({ sessionID: "ses", kind: "primary", model: selected, assistantMessageID });
    return { db, recovery, hidden, usage, notified, state, arms, begin, measured };
}

it("arms once across HTTP, step, execution and compatible session error observations", () => {
    const f = setup();
    f.begin();
    f.recovery.observe({ sessionID: "ses", model, error: JSON.stringify({ error }), status: 400 });
    f.begin();
    const read = () => ({ id: "step", model, error });
    f.recovery.observeTerminal(
        {
            type: "session.step.failed",
            data: { sessionID: "ses", assistantMessageID: "step", error },
        },
        read,
    );
    f.recovery.observeTerminal(
        { type: "session.execution.failed", data: { sessionID: "ses", error } },
        read,
    );
    f.recovery.observeTerminal({ type: "session.error", data: { sessionID: "ses", error } }, read);
    expect(f.arms()).toBe(1);
    expect(f.notified).toEqual(["ses"]);
    expect(f.state()).toMatchObject({ needs_emergency_recovery: 1, detected_context_limit: 0 });
    f.begin("next-step");
    f.recovery.observe({ sessionID: "ses", model, error });
    expect(f.arms()).toBe(2);
    expect(f.notified).toEqual(["ses", "ses"]);
});

it("keeps recovery off when an HTTP authentication failure only quotes a unitless LiteLLM refusal", () => {
    const f = setup();
    f.begin();
    f.recovery.observe({
        sessionID: "ses",
        model,
        status: 401,
        error: '{"error":{"message":"input (485974 tokens) is longer than the model\'s context length (262144)"}}',
    });
    expect(f.arms()).toBe(0);
    expect(f.notified).toEqual([]);
    expect(f.measured).not.toHaveBeenCalled();
});

it("signals the measured fallback only for an unbound genuine provider size refusal", () => {
    const f = setup();
    const refused = {
        sessionID: "ses",
        model,
        error: { code: "context_length_exceeded" },
        status: 400,
    };
    f.begin();
    f.recovery.observe({ ...refused, skipMeasured: true });
    f.begin("unbound");
    f.recovery.observe({ ...refused, status: 429 });
    f.hidden.add("ses");
    f.recovery.observe(refused);
    f.hidden.delete("ses");
    expect(f.measured).not.toHaveBeenCalled();
    f.recovery.observe(refused);
    expect(f.measured).toHaveBeenCalledTimes(1);
    expect(f.measured).toHaveBeenCalledWith("ses", "openai/mock-model", undefined);
});

it.each([
    ["an empty body", ""],
    ["a file upload", "File exceeds the 10 MB upload limit"],
    [
        "an Anthropic byte-size refusal",
        '{"type":"error","error":{"type":"request_too_large","message":"Request exceeds the maximum size"}}',
    ],
])("does not arm from the HTTP hook's 413 with %s", (_name, body) => {
    const f = setup();
    f.begin();
    f.recovery.observe({ sessionID: "ses", model, status: 413, error: body });
    expect(f.arms()).toBe(0);
    expect(f.state()).toMatchObject({ needs_emergency_recovery: 0, detected_context_limit: 0 });
});

it.each([
    ["small", { context: 200_000, output: 32_000 }, 168_000, 0],
    ["large", { context: 1_000_000, output: 32_000 }, 968_000, 350_000],
    ["declared input", { context: 400_000, input: 272_000, output: 32_000 }, 272_000, 0],
    ["equal", { context: 382_000, output: 32_000 }, 350_000, 0],
])("learns a cold cap only below the current OpenCode 2 input window: %s", async (_name, limit, before, stored) => {
    clearModelsDevCache();
    try {
        await refreshModelLimitsFromApi({
            config: {
                providers: async () => ({
                    data: {
                        providers: [
                            {
                                id: model.providerID,
                                models: { [model.id]: { limit } },
                            },
                        ],
                    },
                }),
            },
        } as Parameters<typeof refreshModelLimitsFromApi>[0]);
        const f = setup();
        const context = { db: f.db, sessionID: "ses" };
        expect(resolveContextWindowGeometry(model.providerID, model.id, context)?.usableSoft).toBe(
            before,
        );
        f.begin();
        f.recovery.observe({
            sessionID: "ses",
            model,
            status: 413,
            error: "At about 356,000 tokens, this request is too large to start a new session (limit 350,000).",
        });
        expect(f.state()).toMatchObject({
            needs_emergency_recovery: 1,
            detected_context_limit: stored,
        });
        expect(resolveContextWindowGeometry(model.providerID, model.id, context)?.usableSoft).toBe(
            stored || before,
        );
        if (stored) {
            f.begin("second-refusal");
            f.recovery.observe({
                sessionID: "ses",
                model,
                status: 413,
                error: "At about 406,000 tokens, this request is too large to start a new session (limit 400,000).",
            });
            expect(f.state()).toMatchObject({
                needs_emergency_recovery: 1,
                detected_context_limit: stored,
            });
        }
    } finally {
        clearModelsDevCache();
    }
});

it.each([
    "session.step.failed",
    "session.execution.failed",
    "session.error",
])("arms from %s without an HTTP rejection", (type) => {
    const f = setup();
    f.begin();
    f.recovery.observeTerminal(
        {
            type,
            data: { sessionID: "ses", assistantMessageID: "step", error },
        },
        () => ({ id: "step", model, error }),
    );
    expect(f.arms()).toBe(1);
    expect(f.state()).toMatchObject({ needs_emergency_recovery: 1, detected_context_limit: 0 });
});

it("resolves a stored failing step when no HTTP request snapshot was observed", () => {
    const f = setup();
    f.recovery.observeTerminal(
        { type: "session.execution.failed", data: { sessionID: "ses", error: numbered } },
        () => ({ id: "new-step", model, error: numbered }),
    );
    expect(f.arms()).toBe(1);
    expect(f.state()).toMatchObject({
        needs_emergency_recovery: 1,
        detected_context_limit: 100_000,
        detected_context_limit_model_key: "openai/mock-model",
    });
});

it("persists the provider plan cap rather than the rejected request size", () => {
    const f = setup();
    f.begin();
    f.recovery.observe({
        sessionID: "ses",
        model,
        status: 400,
        error: {
            message:
                "Your plan allows a context of up to 500,000 tokens, this request has an estimated 502,574\n" +
                "(maximum context length exceeded). Shorten the history or start a new session.",
        },
    });
    expect(f.state()).toMatchObject({
        needs_emergency_recovery: 1,
        detected_context_limit: 500_000,
        detected_context_limit_model_key: "openai/mock-model",
    });
    expect(f.usage).toEqual([502_574]);
    clearEmergencyRecovery(f.db, "ses");
    expect(
        resolveTrustedContextLimit(model.providerID, model.id, { db: f.db, sessionID: "ses" }),
    ).toBe(500_000);
});

it("binds a request to its failing step, not a previous accepted reply", () => {
    const f = setup();
    f.recovery.begin({ sessionID: "ses", model, kind: "primary" });
    f.recovery.observeTerminal(
        {
            type: "session.step.failed",
            data: { sessionID: "ses", assistantMessageID: "new-step", error },
        },
        () => ({ id: "new-step", model, error }),
    );
    expect(f.arms()).toBe(1);
});

it("does not read failed-step metadata for ordinary errors or duplicate reports", () => {
    const f = setup();
    f.begin();
    const unexpectedRead = () => {
        throw new Error("unexpected store read");
    };
    f.recovery.observeTerminal(
        {
            type: "session.step.failed",
            data: { sessionID: "ses", error: { message: "service unavailable" } },
        },
        unexpectedRead,
    );
    f.recovery.observe({ sessionID: "ses", model, error });
    f.recovery.observeTerminal(
        { type: "session.execution.failed", data: { sessionID: "ses", error } },
        unexpectedRead,
    );
    expect(f.arms()).toBe(1);
});

it("does not attribute an old-model or old-step failure to a newer request", () => {
    const f = setup();
    f.begin("new-step", { providerID: "other", id: "new-model" });
    f.recovery.observeTerminal(
        {
            type: "session.step.failed",
            data: { sessionID: "ses", assistantMessageID: "old-step", error: numbered },
        },
        () => ({ id: "old-step", model, error: numbered }),
    );
    f.recovery.observe({ sessionID: "ses", model, error: numbered });
    f.recovery.observeTerminal(
        { type: "session.execution.failed", data: { sessionID: "ses", error: numbered } },
        () => ({ id: "new-step", model: { providerID: "other", id: "new-model" } }),
    );
    expect(f.arms()).toBe(0);
    expect(f.state()).toMatchObject({ needs_emergency_recovery: 0, detected_context_limit: 0 });
    f.begin("current-step");
    f.recovery.observeTerminal(
        {
            type: "session.step.failed",
            data: { sessionID: "ses", assistantMessageID: "old-step", error },
        },
        () => ({ id: "old-step", model, error }),
    );
    expect(f.arms()).toBe(0);
});

it("never records overflow for registered hidden children or auxiliary requests", () => {
    const f = setup();
    for (const role of ["historian", "dreamer", "mapper"]) {
        f.recovery.begin({
            sessionID: role,
            model,
            kind: "primary",
            assistantMessageID: "hidden-step",
        });
        f.hidden.add(role);
        f.recovery.observe({ sessionID: role, model, error: numbered });
        f.recovery.observeTerminal(
            { type: "session.execution.failed", data: { sessionID: role, error } },
            () => ({ id: "hidden-step", model, error }),
        );
    }
    f.recovery.begin({ sessionID: "ses", kind: "utility", model });
    f.recovery.observe({ sessionID: "ses", model, error: numbered });
    expect(f.arms()).toBe(0);
    expect(f.state()).toMatchObject({ needs_emergency_recovery: 0, detected_context_limit: 0 });
});

it("compaction off learns only provider-reported limits and never arms recovery", () => {
    const f = setup(true);
    f.begin();
    f.recovery.observe({ sessionID: "ses", model, error });
    expect(f.state()).toMatchObject({ needs_emergency_recovery: 0, detected_context_limit: 0 });
    f.begin("numbered-step");
    f.recovery.observeTerminal(
        {
            type: "session.step.failed",
            data: { sessionID: "ses", assistantMessageID: "numbered-step", error: numbered },
        },
        () => ({ id: "numbered-step", model, error: numbered }),
    );
    expect(f.state()).toMatchObject({
        needs_emergency_recovery: 0,
        detected_context_limit: 100_000,
        detected_context_limit_model_key: "openai/mock-model",
    });
    expect(f.arms()).toBe(0);
    expect(f.usage).toEqual([]);
});

it("rate limits and non-overflow provider errors never arm", () => {
    const f = setup();
    f.begin();
    f.recovery.observe({ sessionID: "ses", model, error: numbered, status: 429 });
    f.recovery.observe({
        sessionID: "ses",
        model,
        error: { ...numbered, type: "provider.rate-limit" },
    });
    f.recovery.observe({
        sessionID: "ses",
        model,
        error: { name: "APIError", data: { ...numbered, statusCode: 429 } },
    });
    f.recovery.observeTerminal(
        {
            type: "session.step.failed",
            data: {
                sessionID: "ses",
                assistantMessageID: "step",
                error: { ...error, status: 429 },
            },
        },
        () => ({ id: "step", model }),
    );
    f.recovery.observe({
        sessionID: "ses",
        model,
        error: { message: "Service unavailable", status: 503 },
    });
    expect(f.arms()).toBe(0);
    expect(f.state()).toMatchObject({ needs_emergency_recovery: 0, detected_context_limit: 0 });
});
