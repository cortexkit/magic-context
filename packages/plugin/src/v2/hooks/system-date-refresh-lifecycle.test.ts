import { expect, spyOn, test } from "bun:test";
import * as dates from "../../hooks/magic-context/system-date-refresh";
import * as prompts from "../../hooks/magic-context/system-prompt-hash";
import { V2StoreReader } from "../store-reader";
import { oc2ContextFixture } from "./__tests__/oc2-context.fixture";

test.each([
    ["system stage is skipped", 713, true],
    ["checkpoint read fails before messages", 714, false],
] as const)("OpenCode 2 releases its date request when the %s", async (_name, seed, skipSystem) => {
    const f = await oc2ContextFixture(seed, {
        area: "system-date-lifecycle",
        configOverrides: { system_prompt_injection: { enabled: !skipSystem } },
    });
    const createPrompt = spyOn(prompts, "createSystemPromptHashHandler");
    const bind = spyOn(dates, "bindSystemDateRequest");
    const latestCompaction = V2StoreReader.prototype.latestCompaction;
    let draftIdentity: object | undefined;
    const reader = spyOn(V2StoreReader.prototype, "latestCompaction").mockImplementation(
        function (this: V2StoreReader, sessionID: string) {
            if (
                !skipSystem &&
                sessionID === f.session &&
                bind.mock.calls.some(([, request]) => request?.identity === draftIdentity)
            )
                throw new Error("Host checkpoint read failed");
            return latestCompaction.call(this, sessionID);
        },
    );
    try {
        const attempt = await f.attempt((draft) => {
            draftIdentity = draft;
        });
        if (skipSystem) {
            expect(attempt.error).toBeUndefined();
            expect(attempt.logs.join("\n")).toContain("system-prompt-hash skipped");
        } else {
            expect(attempt.error).toBeDefined();
            expect(attempt.logs.join("\n")).toContain("Host checkpoint read failed");
        }
        const output = bind.mock.calls.find(([, request]) => request?.identity === attempt.draft)?.[0];
        expect(output).toBeDefined();
        const history = createPrompt.mock.calls[0]![0].historyRefreshSessions;
        expect(dates.systemDateRequestForOutput(history, output!)).toBeUndefined();
    } finally {
        reader.mockRestore();
        bind.mockRestore();
        createPrompt.mockRestore();
        await f.cleanup();
    }
});
