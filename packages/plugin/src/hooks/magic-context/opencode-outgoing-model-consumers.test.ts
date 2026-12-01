/// <reference types="bun-types" />

/**
 * Every part of an OpenCode transform pass that acts on "the request goes to a
 * different model than before" must see the switch on the pass that makes it,
 * on OpenCode 1 and OpenCode 2 alike.
 *
 * OpenCode 1 sends the request to the model on the newest user message.
 * OpenCode 2 sends it to the model on the draft, which the plugin keeps as the
 * session's live model; after a restart (or on a fork) that live model is
 * empty until the first pass, and the newest user message still names the
 * selected model. On a switching turn the last assistant message names the
 * previous model on both hosts, so it is the last resort.
 *
 * Each test runs one pass on the old model, then the switching pass, and
 * checks one consumer of the switch:
 * - the detected window limit and recovery flag learned on the old model;
 * - the calibration ratios the pass sizes with;
 * - the live model that the threshold, the history-head fold signal and the
 *   served-model record read later in the pass;
 * - the history head's model-change fold;
 * - the request-tools record that releases signed thinking bound to a tool
 *   list, which is kept per model.
 */

import { afterEach, beforeEach, describe, expect, it, spyOn } from "bun:test";
import { rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { __resetMessageIndexAsyncForTests } from "../../features/magic-context/message-index-async";
import { v2RequestToolsFingerprint } from "../../features/magic-context/request-tool-definitions";
import { createScheduler } from "../../features/magic-context/scheduler";
import { sessionDecisionCalibration } from "../../features/magic-context/session-decision-calibration";
import {
    closeDatabase,
    getOrCreateSessionMeta,
    getOverflowState,
    openDatabase,
    recordOverflowDetected,
    updateSessionMeta,
} from "../../features/magic-context/storage";
import { createTagger } from "../../features/magic-context/tagger";
import { __test as transformDecisionTest } from "../../features/magic-context/transform-decision-log";
import * as loggerModule from "../../shared/logger";
import { clearModelsDevCache } from "../../shared/models-dev-cache";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";
import { resetLkgSlotsForTest } from "./lkg-slot";
import { __ignoredNotificationTest } from "./send-session-notification";
import { createTransform, type TransformDeps } from "./transform";

// Both models bind signed thinking to the request's tools, so the
// request-tools record is kept for each of them.
const PROVIDER = "gateway";
const OLD = { providerID: PROVIDER, modelID: "claude-fable-5-2" };
const NEW = { providerID: PROVIDER, modelID: "claude-mythos-5-2" };
const OLD_KEY = `${PROVIDER}/${OLD.modelID}`;
const NEW_KEY = `${PROVIDER}/${NEW.modelID}`;

type Model = { providerID: string; modelID: string };
type Message = { info: Record<string, unknown> & { id: string; role: string }; parts: unknown[] };

const tempDirs: string[] = [];
const originalXdgDataHome = process.env.XDG_DATA_HOME;
const originalXdgCacheHome = process.env.XDG_CACHE_HOME;

beforeEach(() => {
    __ignoredNotificationTest.setHoldDetector(() => false);
});

afterEach(() => {
    __ignoredNotificationTest.reset();
    __resetMessageIndexAsyncForTests();
    transformDecisionTest.reset();
    resetLkgSlotsForTest();
    closeDatabase();
    clearModelsDevCache();
    if (originalXdgDataHome === undefined) delete process.env.XDG_DATA_HOME;
    else process.env.XDG_DATA_HOME = originalXdgDataHome;
    if (originalXdgCacheHome === undefined) delete process.env.XDG_CACHE_HOME;
    else process.env.XDG_CACHE_HOME = originalXdgCacheHome;
    for (const dir of tempDirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

function tempDir(prefix: string): string {
    const dir = createTestTempDirFromPath(join(tmpdir(), prefix));
    tempDirs.push(dir);
    return dir;
}

function user(sessionId: string, id: string, model: Model): Message {
    return {
        info: { id, role: "user", sessionID: sessionId, model: { ...model } },
        parts: [{ type: "text", text: `task ${id}` }],
    };
}

function assistant(sessionId: string, id: string, model: Model): Message {
    return {
        info: { id, role: "assistant", sessionID: sessionId, ...model, finish: "stop" },
        parts: [{ type: "text", text: `answer ${id}` }],
    };
}

type Host = "v1" | "v2";
/**
 * cold: the plugin restarted after the reply on the old model, so the live
 * model is empty and the newest user message names the new model.
 * live: the host already named the new model before the pass. On OpenCode 2
 * that is the draft, while the newest user message still names the old model;
 * on OpenCode 1 the newest user message names the new model.
 */
type Scenario = "cold" | "live";

function transformFor(
    host: Host,
    db: NonNullable<ReturnType<typeof openDatabase>>,
    sessionId: string,
    liveModels: Map<string, Model>,
    project: string,
) {
    const tools = { read: { description: "Read a file", input: { type: "object" } } };
    const deps: TransformDeps = {
        db,
        tagger: createTagger(),
        scheduler: createScheduler({ executeThresholdPercentage: 65 }),
        contextUsageMap: new Map(),
        protectedTokens: 0,
        clearReasoningAge: 50,
        historyRefreshSessions: new Set(),
        pendingMaterializationSessions: new Set(),
        lastHeuristicsTurnId: new Map(),
        liveModelBySession: liveModels,
        getModelKey: (id: string) => {
            const model = liveModels.get(id);
            return model ? `${model.providerID}/${model.modelID}` : undefined;
        },
        sessionDirectoryBySession: new Map([[sessionId, project]]),
        directory: project,
        projectPath: project,
        historianRunnable: false,
        hostRawMessages: () => [],
        hostMessageReconciliationSource: () => [],
        hostPrepareRawOrdinals: async () => true,
        hostModelFallback: () => null,
        memoryConfig: { enabled: false, injectionBudgetTokens: 1000, autoPromote: false },
        client: {
            session: {
                get: async () => ({ data: { directory: project } }),
                abort: async () => ({ data: true }),
                prompt: async () => ({}),
            },
        } as unknown as TransformDeps["client"],
        getRequestToolsFingerprint: () => v2RequestToolsFingerprint(tools),
        ...(host === "v2"
            ? {
                  storeGeneration: "v2",
                  hostCleanupCompactionMarkers: () => ({
                      verified: true,
                      removedLineages: 0,
                      removedRows: 0,
                      retainedLineages: 0,
                  }),
              }
            : {}),
    };
    return createTransform(deps);
}

/**
 * One pass on the old model, then the switching pass. Returns the switching
 * pass's log lines and the live model map it left behind.
 */
async function switchingPass(host: Host, scenario: Scenario) {
    const home = tempDir(`outgoing-model-${host}-${scenario}-`);
    process.env.XDG_DATA_HOME = home;
    process.env.XDG_CACHE_HOME = home;
    const project = tempDir(`outgoing-model-project-${host}-${scenario}-`);
    const db = openDatabase();
    if (!db) throw new Error("isolated database unavailable");
    const sessionId = `ses-outgoing-model-${host}-${scenario}`;
    getOrCreateSessionMeta(db, sessionId);
    updateSessionMeta(db, sessionId, { systemPromptHash: "system-v1" });

    let liveModels = new Map<string, Model>([[sessionId, { ...OLD }]]);
    let transform = transformFor(host, db, sessionId, liveModels, project);
    const messages: Message[] = [user(sessionId, "u1", OLD)];
    await transform({}, { messages: structuredClone(messages) } as never);

    // The reply on the old model was measured, and its provider reported a
    // window limit that belongs to the old model.
    updateSessionMeta(db, sessionId, {
        lastContextPercentage: 30,
        lastInputTokens: 60_000,
        lastObservedModelKey: OLD_KEY,
        lastUsageContextLimit: 400_000,
    });
    recordOverflowDetected(db, sessionId, 198_000, OLD_KEY, "provider_overflow", "combined");
    expect(sessionDecisionCalibration(db, sessionId).modelKey).toBe(OLD_KEY);

    messages.push(assistant(sessionId, "a1", OLD));
    if (scenario === "cold") {
        liveModels = new Map();
        transform = transformFor(host, db, sessionId, liveModels, project);
        messages.push(user(sessionId, "u2", NEW));
    } else {
        liveModels.set(sessionId, { ...NEW });
        messages.push(user(sessionId, "u2", host === "v2" ? OLD : NEW));
    }
    const log = spyOn(loggerModule, "sessionLog");
    try {
        await transform({}, { messages: structuredClone(messages) } as never);
        const lines = log.mock.calls
            .filter(([id]) => id === sessionId)
            .map(([, ...parts]) => parts.map(String).join(" "));
        return { db, sessionId, lines, liveModels };
    } finally {
        log.mockRestore();
    }
}

/**
 * OpenCode 2 names the model of the request being prepared on the draft, so a
 * session whose user rows still name the old model has already switched. The
 * pass that switches rebuilds the history head once; a head kept from the old
 * model and rebuilt one pass later would make the new model write its cache
 * twice.
 */
describe("OpenCode 2, a model switch between turns", () => {
    it("rebuilds the history head on the switching pass and not again on the next pass", async () => {
        const home = tempDir("outgoing-model-mid-session-");
        process.env.XDG_DATA_HOME = home;
        process.env.XDG_CACHE_HOME = home;
        const project = tempDir("outgoing-model-mid-session-project-");
        const db = openDatabase();
        if (!db) throw new Error("isolated database unavailable");
        const sessionId = "ses-outgoing-model-mid-session";
        getOrCreateSessionMeta(db, sessionId);
        updateSessionMeta(db, sessionId, { systemPromptHash: "system-v1" });
        const liveModels = new Map<string, Model>([[sessionId, { ...OLD }]]);
        const transform = transformFor("v2", db, sessionId, liveModels, project);
        const messages: Message[] = [user(sessionId, "u1", OLD)];
        const pass = async () => {
            const served = structuredClone(messages);
            const log = spyOn(loggerModule, "sessionLog");
            try {
                await transform({}, { messages: served } as never);
                const lines = log.mock.calls
                    .filter(([id]) => id === sessionId)
                    .map(([, ...parts]) => parts.map(String).join(" "));
                return { served: served.map((message) => JSON.stringify(message)), lines };
            } finally {
                log.mockRestore();
            }
        };
        await pass();
        updateSessionMeta(db, sessionId, {
            lastContextPercentage: 30,
            lastInputTokens: 60_000,
            lastObservedModelKey: OLD_KEY,
            lastUsageContextLimit: 400_000,
        });

        // The switching pass: the draft names the new model, the newest user
        // row still names the old one.
        liveModels.set(sessionId, { ...NEW });
        messages.push(assistant(sessionId, "a1", OLD), user(sessionId, "u2", OLD));
        const switching = await pass();
        // The next turn on the new model.
        messages.push(assistant(sessionId, "a2", NEW), user(sessionId, "u3", NEW));
        const next = await pass();

        const folded = (lines: string[]) =>
            lines.some((line) => line.includes("m[0] HARD fold decision: reason=model_change"));
        const permitted = (lines: string[]) =>
            lines.some((line) => line.startsWith("rewrite permission: allowed=true"));
        expect(folded(switching.lines)).toBe(true);
        expect(permitted(switching.lines)).toBe(true);
        expect(folded(next.lines)).toBe(false);
        expect(permitted(next.lines)).toBe(false);
        // The next request extends the switching request: the new model's cache
        // written on the switching pass is read, not written again.
        expect(next.served.slice(0, switching.served.length)).toEqual(switching.served);
    });
});

for (const host of ["v1", "v2"] as const) {
    const name = host === "v1" ? "OpenCode 1" : "OpenCode 2";
    for (const scenario of ["cold", "live"] as const) {
        describe(`${name}, switching pass with ${scenario === "cold" ? "no live model after a restart" : "the new model already live"}`, () => {
            it("clears the old model's detected limit and its recovery flag", async () => {
                const { db, sessionId } = await switchingPass(host, scenario);
                const overflow = getOverflowState(db, sessionId);
                expect(overflow.detectedContextLimit).toBe(0);
                expect(overflow.detectedContextLimitModelKey).toBeNull();
                expect(overflow.needsEmergencyRecovery).toBe(false);
            });

            it("sizes the pass with the new model's calibration", async () => {
                const { db, sessionId, lines } = await switchingPass(host, scenario);
                expect(sessionDecisionCalibration(db, sessionId).modelKey).toBe(NEW_KEY);
                expect(lines.some((line) => line.includes("(bust=model-switch)"))).toBe(true);
            });

            it("leaves the new model as the live model the rest of the pass reads", async () => {
                const { sessionId, lines, liveModels } = await switchingPass(host, scenario);
                expect(liveModels.get(sessionId)).toEqual(NEW);
                expect(
                    lines.some((line) => line.includes(`transform threshold: model=${NEW_KEY} `)),
                ).toBe(true);
            });

            it("folds the history head for the model change", async () => {
                const { lines } = await switchingPass(host, scenario);
                expect(
                    lines.some((line) =>
                        line.includes("m[0] HARD fold decision: reason=model_change"),
                    ),
                ).toBe(true);
            });

            it("keeps the request tools record under the new model", async () => {
                const { lines } = await switchingPass(host, scenario);
                expect(
                    lines.some((line) =>
                        line.includes(`request tools fingerprint adopted for model=${NEW_KEY}`),
                    ),
                ).toBe(true);
                expect(lines.some((line) => line.includes(`model=${OLD_KEY}`))).toBe(false);
            });
        });
    }
}
