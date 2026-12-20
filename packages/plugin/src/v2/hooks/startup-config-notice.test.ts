import { afterEach, expect, spyOn, test } from "bun:test";
import { MagicContextConfigSchema } from "../../config/schema/magic-context";
import * as logger from "../../shared/logger";
import * as notifications from "../../shared/rpc-notifications";
import {
    reportV2StartupConfigWarnings,
    resetStartupConfigNoticesForTest,
} from "./startup-config-notice";

afterEach(() => {
    resetStartupConfigNoticesForTest();
});

function config(raw: Record<string, unknown>, configWarnings?: string[]) {
    return {
        ...MagicContextConfigSchema.parse(raw),
        ...(configWarnings ? { configWarnings } : {}),
    } as Parameters<typeof reportV2StartupConfigWarnings>[0];
}

test("a model setting without a provider is queued once as a warning toast", () => {
    const push = spyOn(notifications, "pushNotification").mockImplementation(() => {});
    const log = spyOn(logger, "log").mockImplementation(() => {});
    try {
        const malformed = config({ dreamer: { opencode: { model: "gpt-5-secret" } } }, ["other"]);
        reportV2StartupConfigWarnings(malformed);
        reportV2StartupConfigWarnings(malformed);

        expect(push).toHaveBeenCalledTimes(1);
        const [kind, payload, sessionId] = push.mock.calls[0]!;
        expect(kind).toBe("toast");
        expect(sessionId).toBeUndefined();
        expect(payload).toEqual({
            variant: "warning",
            message: [
                "Magic Context: Check the model settings in magic-context.jsonc.",
                "  dreamer.opencode.model: use provider/model. Dreamer skips tasks that use this default until it is fixed.",
            ].join("\n"),
        });
        expect(JSON.stringify(payload)).not.toContain("gpt-5-secret");
        expect(log.mock.calls.map(([line]) => String(line))).toContain(
            "[magic-context] config warning: other",
        );
    } finally {
        push.mockRestore();
        log.mockRestore();
    }
});

test("valid and absent models queue nothing", () => {
    const push = spyOn(notifications, "pushNotification").mockImplementation(() => {});
    const log = spyOn(logger, "log").mockImplementation(() => {});
    try {
        reportV2StartupConfigWarnings(config({ dreamer: { opencode: { model: "openai/gpt-5" } } }));
        reportV2StartupConfigWarnings(config({}));
        expect(push).not.toHaveBeenCalled();
    } finally {
        push.mockRestore();
        log.mockRestore();
    }
});
