import { afterEach, expect, spyOn, test } from "bun:test";
import { parsePluginConfig } from "../../config";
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
        const malformed = config({ dreamer: { opencode: { model: "gpt-5-secret" } } });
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
    } finally {
        push.mockRestore();
        log.mockRestore();
    }
});

test("settings without effect are queued once per process as a warning toast", () => {
    const push = spyOn(notifications, "pushNotification").mockImplementation(() => {});
    const log = spyOn(logger, "log").mockImplementation(() => {});
    try {
        const loaded = parsePluginConfig({
            dreamer: { prompt: "ignored" },
            protected_tags: 5,
        });
        reportV2StartupConfigWarnings(loaded);
        // Another project of the same process repeats one warning and adds one.
        reportV2StartupConfigWarnings(config({}, [...loaded.configWarnings!, "[config] other"]));
        reportV2StartupConfigWarnings(loaded);

        expect(push.mock.calls).toEqual([
            [
                "toast",
                {
                    variant: "warning",
                    duration: 15_000,
                    message: [
                        "Magic Context: Check your settings in magic-context.jsonc.",
                        "  dreamer.prompt has no effect; remove it from your settings.",
                        "  protected_tags is deprecated and ignored; use protected_tokens instead.",
                    ].join("\n"),
                },
            ],
            [
                "toast",
                {
                    variant: "warning",
                    duration: 15_000,
                    message: "Magic Context: Check your settings in magic-context.jsonc.\n  other",
                },
            ],
        ]);
        expect(log.mock.calls.map(([line]) => String(line))).toContain(
            "[magic-context] config warning: [config] other",
        );
    } finally {
        push.mockRestore();
        log.mockRestore();
    }
});

test("a long list of warnings is cut and points to the log", () => {
    const push = spyOn(notifications, "pushNotification").mockImplementation(() => {});
    const log = spyOn(logger, "log").mockImplementation(() => {});
    try {
        reportV2StartupConfigWarnings(
            config(
                {},
                Array.from({ length: 7 }, (_, index) => `[user config] setting ${index}`),
            ),
        );
        const lines = String(push.mock.calls[0]?.[1].message).split("\n");
        expect(lines).toHaveLength(7);
        expect(lines[5]).toBe("  [user config] setting 4");
        expect(lines[6]).toBe("  2 more. The Magic Context log lists all of them.");
        expect(log).toHaveBeenCalledTimes(7);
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
