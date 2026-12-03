import { expect, spyOn, test } from "bun:test";
import { getTagsBySession } from "../../features/magic-context/storage";
import * as wireCount from "../../hooks/magic-context/final-wire-token-estimate";
import { refusalHistoryDigest } from "../../hooks/magic-context/provider-refusal-count";
import { oc2ContextFixture } from "./__tests__/oc2-context.fixture";
import type { SessionContext } from "./types";

const refusal = JSON.stringify({ error: { name: "ContextOverflowError", message: "refused" } });

function hostEvents() {
    type Event = {
        type: "session.step.failed";
        data: { sessionID: string; assistantMessageID: string; error: unknown };
    };
    const queue: { event: Event; acknowledged: () => void }[] = [];
    let wake: (() => void) | undefined;
    return {
        emit(event: Event) {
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

test.each([
    "rejected",
    "accepted-retry",
    "shortened-prompt",
    "rowless-checkpoint-probe",
    "restored-auto-checkpoint",
    "compacted-history",
] as const)("OpenCode 2 uses the refused HTTP request only for its next unchanged pass: %s", async (outcome) => {
    const fixture = await oc2ContextFixture(860, {
        area: "size-refusal-context",
        instructions: false,
        temporal: false,
        cacheTtl: "never",
        limit: { context: 100_000, input: 90_000 },
    });
    try {
        if (outcome === "compacted-history") fixture.compartment(1);
        await fixture.pass();
        fixture.user("Inspect the reports.", 1000);
        for (let n = 0; n < 6; n++)
            fixture.respondWithTool(
                {
                    name: "bash",
                    input: { command: `step ${n}` },
                    output: `output-${n} ${" the".repeat(7_500)}`,
                },
                100,
            );
        fixture.user(" the".repeat(7_500), 1000);
        const before = await fixture.pass();
        expect(before.bytes).toContain("output-0");
        await fixture.httpReply(before.draft, 400, refusal);
        if (outcome === "accepted-retry") await fixture.httpReply(before.draft, 200);
        if (outcome === "rowless-checkpoint-probe") await fixture.prepareCompaction();
        if (outcome === "restored-auto-checkpoint") await fixture.fold(0);
        if (outcome === "compacted-history") await fixture.nativeFold(3, 1, "", "manual");
        const after = await fixture.pass((draft) => {
            if (outcome === "shortened-prompt") {
                const message = draft.messages.at(-1);
                if (message?.role === "user")
                    message.content = [{ type: "text", text: "Continue." }];
            }
        });
        const dropped = getTagsBySession(fixture.db, fixture.session).filter(
            (tag) => tag.type === "tool" && tag.status === "dropped",
        );
        if (
            outcome === "rejected" ||
            outcome === "rowless-checkpoint-probe" ||
            outcome === "restored-auto-checkpoint"
        ) {
            expect(dropped.length).toBeGreaterThan(0);
            expect(after.bytes.length).toBeLessThan(before.bytes.length / 2);
        } else {
            expect(dropped).toHaveLength(0);
            if (outcome !== "compacted-history") expect(after.bytes).toContain("output-0");
        }
    } finally {
        await fixture.cleanup();
    }
}, 60_000);

test.each([
    ["delayed accepted assistant", false, false, false],
    ["new failed assistant", true, false, true],
    ["delayed assistant after restart", false, true, false],
    ["new assistant after restart", true, true, false],
] as const)(
    "OpenCode 2 terminal-only refusal counts only a newly prepared failed step: %s",
    async (_, newAssistant, restart, shouldDrop) => {
        const events = hostEvents();
        const fixture = await oc2ContextFixture(861, {
            area: "size-refusal-terminal",
            instructions: false,
            temporal: false,
            cacheTtl: "never",
            limit: { context: 100_000, input: 90_000 },
            eventStream: events.stream,
        });
        const measure = spyOn(wireCount, "estimateFrozenRequestInputTokens");
        try {
            await fixture.pass();
            fixture.user("Inspect the reports.", 1000);
            for (let n = 0; n < 6; n++)
                fixture.respondWithTool(
                    {
                        name: "bash",
                        input: { command: `step ${n}` },
                        output: `output-${n} ${" the".repeat(7_500)}`,
                    },
                    100,
                );
            const accepted = await fixture.pass();
            expect(measure).not.toHaveBeenCalled();
            await fixture.httpReply(accepted.draft, 200);
            await fixture.pass();
            if (newAssistant) fixture.respond(1, 100);
            const assistantMessageID = fixture.rows.at(-1)?.id;
            if (!assistantMessageID) throw new Error("test assistant row missing");
            if (restart) await fixture.restart();
            await events.emit({
                type: "session.step.failed",
                data: {
                    sessionID: fixture.session,
                    assistantMessageID,
                    error: { name: "ContextOverflowError", message: "refused" },
                },
            });
            expect(measure).toHaveBeenCalledTimes(shouldDrop ? 1 : 0);
            const after = await fixture.pass();
            const dropped = getTagsBySession(fixture.db, fixture.session).filter(
                (tag) => tag.type === "tool" && tag.status === "dropped",
            );
            expect(dropped.length > 0).toBe(shouldDrop);
            expect(after.bytes.includes("output-0")).toBe(!shouldDrop);
        } finally {
            measure.mockRestore();
            await fixture.cleanup();
        }
    },
    60_000,
);

function firstPart(draft: SessionContext, type: string): Record<string, unknown> {
    for (const message of draft.messages) {
        const part = message.content.find((candidate) => candidate.type === type);
        if (part) return part;
    }
    throw new Error(`test draft has no ${type} part`);
}

// A count measures one request. On the next pass it is evidence only if every
// message of that request opens the host's restored input unchanged; content
// counts, not ids or lengths. Appending after them is the user sending again.
test.each<[string, (draft: SessionContext) => void, boolean]>([
    [
        "the newest prompt replaced in place by text of the same length",
        (draft) => {
            const part = draft.messages.at(-1)!.content[0]!;
            part.text = "x".repeat(String(part.text).length);
        },
        false,
    ],
    [
        "the newest prompt replaced in place by longer text",
        (draft) => {
            const part = draft.messages.at(-1)!.content[0]!;
            part.text = `${"x".repeat(String(part.text).length)} and a little more`;
        },
        false,
    ],
    [
        "an older prompt edited",
        (draft) => {
            const part = draft.messages.filter((message) => message.role === "user").at(-2)!
                .content[0]!;
            part.text = String(part.text).replace("Inspect", "Inspekt");
        },
        false,
    ],
    [
        "a tool result edited",
        (draft) => {
            const result = firstPart(draft, "tool-result").result as { value: string };
            result.value = result.value.replace("output-0", "output-9");
        },
        false,
    ],
    [
        "a new prompt appended",
        (draft) => {
            draft.messages.push({ role: "user", content: [{ type: "text", text: "Continue." }] });
        },
        true,
    ],
])(
    "OpenCode 2 uses a refused count only for the same request content: %s",
    async (_, edit, shouldDrop) => {
        const fixture = await oc2ContextFixture(862, {
            area: "size-refusal-content",
            instructions: false,
            temporal: false,
            cacheTtl: "never",
            limit: { context: 100_000, input: 90_000 },
        });
        try {
            await fixture.pass();
            fixture.user("Inspect the reports.", 1000);
            for (let n = 0; n < 6; n++)
                fixture.respondWithTool(
                    {
                        name: "bash",
                        input: { command: `step ${n}` },
                        output: `output-${n} ${" the".repeat(7_500)}`,
                    },
                    100,
                );
            fixture.user(" the".repeat(7_500), 1000);
            const before = await fixture.pass();
            await fixture.httpReply(before.draft, 400, refusal);
            try {
                await fixture.pass(edit);
            } catch {
                // This fixture has no host notification seam; drops are persisted before it.
            }
            const dropped = getTagsBySession(fixture.db, fixture.session).filter(
                (tag) => tag.type === "tool" && tag.status === "dropped",
            );
            // Without a usable count the planner, at this pressure, drops nothing.
            expect(dropped.length > 0).toBe(shouldDrop);
        } finally {
            await fixture.cleanup();
        }
    },
    60_000,
);

test("an ordinary OpenCode 2 pass never serializes or hashes its history", async () => {
    const fixture = await oc2ContextFixture(863, {
        area: "size-refusal-digest-cost",
        instructions: false,
        temporal: false,
        cacheTtl: "never",
        limit: { context: 100_000, input: 90_000 },
    });
    const serialize = spyOn(refusalHistoryDigest, "serialize");
    const hash = spyOn(refusalHistoryDigest, "hash");
    try {
        await fixture.pass();
        fixture.user("Inspect the reports.", 1000);
        fixture.respondWithTool(
            { name: "bash", input: { command: "step" }, output: "output" },
            100,
        );
        const accepted = await fixture.pass();
        await fixture.httpReply(accepted.draft, 200);
        fixture.user("Continue.", 1000);
        const failed = await fixture.pass();
        await fixture.httpReply(failed.draft, 500, "upstream failure");
        await fixture.pass();
        expect(serialize).not.toHaveBeenCalled();
        expect(hash).not.toHaveBeenCalled();
        // A size refusal digests the refused request, so the spies would see it.
        const refused = await fixture.pass();
        await fixture.httpReply(refused.draft, 400, refusal);
        expect(serialize.mock.calls.length).toBeGreaterThan(0);
        expect(hash.mock.calls.length).toBeGreaterThan(0);
    } finally {
        serialize.mockRestore();
        hash.mockRestore();
        await fixture.cleanup();
    }
}, 60_000);

// A count is used only by a pass whose model equals the refused request's model.
// Selecting another model and selecting the refused one again, with no request in
// between, changes neither the model nor the history the next request is sent
// with, so the count is still true evidence for that request: the extra drops are
// the recovery the count exists for, not a leak. Hosts do not track model
// selections for this. A pass on the other model, by contrast, discards the count.
async function droppedAfterModelSwitch(
    seed: number,
    refuse: boolean,
    passOnOtherModel: boolean,
): Promise<number[]> {
    const fixture = await oc2ContextFixture(seed, {
        area: "size-refusal-model-switch",
        instructions: false,
        temporal: false,
        cacheTtl: "never",
        limit: { context: 100_000, input: 90_000 },
    });
    // A pass the fixture cannot finish (it has no host notification seam) has
    // already persisted its drops.
    const pass = () => fixture.pass().catch(() => undefined);
    try {
        await fixture.pass();
        fixture.user("Inspect the reports.", 1000);
        for (let n = 0; n < 6; n++)
            fixture.respondWithTool(
                {
                    name: "bash",
                    input: { command: `step ${n}` },
                    output: `output-${n} ${" the".repeat(7_500)}`,
                },
                100,
            );
        fixture.user("Continue.", 1000);
        const before = await fixture.pass();
        const refusedModel = before.draft.model.id;
        if (refuse) await fixture.httpReply(before.draft, 400, refusal);
        fixture.setModel("another-model");
        if (passOnOtherModel) await pass();
        fixture.setModel(refusedModel);
        await pass();
        return getTagsBySession(fixture.db, fixture.session)
            .filter((tag) => tag.type === "tool" && tag.status === "dropped")
            .map((tag) => tag.tagNumber);
    } finally {
        await fixture.cleanup();
    }
}

test("OpenCode 2 keeps a refused count across a model selected away and back with no request between", async () => {
    const control = await droppedAfterModelSwitch(864, false, false);
    const refused = await droppedAfterModelSwitch(864, true, false);
    expect(refused.length).toBeGreaterThan(control.length);
}, 60_000);

test("OpenCode 2 discards a refused count on a pass to another model, even after switching back", async () => {
    const control = await droppedAfterModelSwitch(865, false, true);
    const refused = await droppedAfterModelSwitch(865, true, true);
    expect(refused).toEqual(control);
}, 60_000);
