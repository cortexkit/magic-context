import { expect, spyOn, test } from "bun:test";
import { updateSessionMeta } from "../../features/magic-context/storage-meta";
import {
    getOverflowState,
    loadPersistedUsage,
} from "../../features/magic-context/storage-meta-persisted";
import * as proof from "../../hooks/magic-context/opencode-proven-floor";
import * as served from "../../hooks/magic-context/served-check";
import * as models from "../../shared/models-dev-cache";
import * as notifications from "../../shared/rpc-notifications";
import { deriveWindowGeometry } from "../../shared/window-geometry";
import { oc2ContextFixture } from "./__tests__/oc2-context.fixture";
import { V2ContextRefusal } from "./refusal";

const model = "generate-refusal";
const limit = { context: 20_000, output: 1_024 };
const oversized = "side question beyond the window ".repeat(18_000);

test.each([
    [12291, "2.4.4", "checkpoint-over-window"],
    [12292, "2.6.7", "image-budget-fit-estimate"],
    [12293, "2.6.7", "image-budget-over-window"],
] as const)("generate refuses only the side request (%i, %s, %s)", async (seed, appVersion, arm) => {
    const f = await oc2ContextFixture(seed, {
        area: "generate-refusal",
        appVersion,
        model,
        limit,
        mockStorageBoot: false,
    });
    const interrupt = spyOn(f.hostSession, "interrupt");
    const note = spyOn(served, "noteServedRefusal");
    const notify = spyOn(notifications, "pushNotification");
    try {
        // Neither admission nor refusal may repair this unverified legacy floor.
        updateSessionMeta(f.db, f.session, {
            lastObservedModelKey: `openai/${model}`,
            observedSafeInputTokens: 500_000,
            lastUsageContextLimit: 500_000,
            lastInputTokens: 10_000,
        });
        const changes = () => f.db.prepare("SELECT total_changes() AS n").get();
        const before = changes();
        await f.generate("A short question.");
        const refusal = await f
            .generate(oversized, (draft) => {
                if (arm === "checkpoint-over-window")
                    draft.messages.unshift(f.checkpointMessage("checkpoint", "Previous work", ""));
                if (arm === "image-budget-fit-estimate") draft.tools.read!.input = undefined;
            })
            .catch((error: unknown) => error);
        expect(refusal).toBeInstanceOf(V2ContextRefusal);
        if (arm === "image-budget-fit-estimate")
            expect((refusal as Error).cause).toEqual(
                new Error("Checkpoint request has an unserializable tool schema"),
            );
        expect(f.sessionLogs()).toContainEqual(expect.stringContaining(`arm=${arm}`));
        expect(interrupt).not.toHaveBeenCalled();
        expect(note).not.toHaveBeenCalled();
        expect(notify).not.toHaveBeenCalled();
        expect(getOverflowState(f.db, f.session).needsEmergencyRecovery).toBe(false);
        expect(changes()).toEqual(before);
    } finally {
        notify.mockRestore();
        note.mockRestore();
        interrupt.mockRestore();
        await f.cleanup();
    }
});

test("generate respects a provider wall without clearing the primary session's proof", async () => {
    const f = await oc2ContextFixture(12294, {
        area: "generate-refusal",
        appVersion: "2.6.7",
        model,
        limit,
        mockStorageBoot: false,
    });
    const geometry = spyOn(models, "getSdkWindowGeometry").mockReturnValue(
        deriveWindowGeometry("openai", model, undefined, { providerLimit: limit }),
    );
    try {
        const modelKey = `openai/${model}`;
        updateSessionMeta(f.db, f.session, {
            lastObservedModelKey: modelKey,
            observedSafeInputTokens: 500_000,
        });
        proof.recordOpenCodeProvenInputFloor(f.db, f.session, modelKey, 500_000);
        const changes = () => f.db.prepare("SELECT total_changes() AS n").get();
        const before = changes();
        await f.generate("A short question.");
        await expect(f.generate(oversized)).rejects.toThrow("over the model's context window");
        expect(geometry).toHaveBeenCalled();
        expect(changes()).toEqual(before);
    } finally {
        geometry.mockRestore();
        await f.cleanup();
    }
});

test("generate uses model-matched usage but not a denominator invalidated by a legacy proof", async () => {
    const f = await oc2ContextFixture(12295, {
        area: "generate-refusal",
        appVersion: "2.6.7",
        model: "unknown-generate-model",
        listModels: () => [],
        mockStorageBoot: false,
    });
    try {
        updateSessionMeta(f.db, f.session, {
            lastObservedModelKey: "openai/unknown-generate-model",
            lastInputTokens: 10_000,
            lastUsageContextLimit: 20_000,
        });
        await expect(f.generate(oversized)).rejects.toThrow("over the model's context window");
        updateSessionMeta(f.db, f.session, { observedSafeInputTokens: 500_000 });
        const changes = () => f.db.prepare("SELECT total_changes() AS n").get();
        const before = changes();
        await f.generate(oversized);
        expect(f.sessionLogs()).toContainEqual(expect.stringContaining("input window unavailable"));
        expect(changes()).toEqual(before);
    } finally {
        await f.cleanup();
    }
});

test("generate falls back to saved usage without repairing a legacy floor after a failed proof read", async () => {
    const f = await oc2ContextFixture(12296, {
        area: "generate-refusal",
        appVersion: "2.6.7",
        model: "unknown-generate-model",
        listModels: () => [],
        mockStorageBoot: false,
    });
    const read = spyOn(proof, "readOpenCodeProvenInputFloor");
    try {
        updateSessionMeta(f.db, f.session, {
            lastObservedModelKey: "openai/unknown-generate-model",
            lastInputTokens: 10_000,
            lastUsageContextLimit: 20_000,
            observedSafeInputTokens: 500_000,
        });
        const changes = () => f.db.prepare("SELECT total_changes() AS n").get();
        const before = changes();
        // A successful proof read would identify the legacy floor and skip the usage fallback.
        read.mockImplementationOnce(() => {
            throw new Error("database is busy");
        });
        const result = await f.generate(oversized).catch((error: unknown) => error);
        expect(read).toHaveBeenCalled();
        expect(loadPersistedUsage(f.db, f.session)).toMatchObject({
            lastUsageContextLimit: 20_000,
            observedSafeInputTokens: 500_000,
        });
        expect(changes()).toEqual(before);
        expect(result).toBeInstanceOf(V2ContextRefusal);
    } finally {
        read.mockRestore();
        await f.cleanup();
    }
});
