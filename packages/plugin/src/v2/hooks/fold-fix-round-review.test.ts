import { expect, test } from "bun:test";
import { oc2ContextFixture } from "./__tests__/oc2-context.fixture";
import type { SessionContext } from "./types";

test("review: an effort marker is served once in its place after the host hides it and the row it precedes", async () => {
    const f = await oc2ContextFixture(9831, {
        area: "fold-fix-round-review",
        host: "2.1.0",
        instructions: false,
        temporal: false,
        cacheTtl: "never",
    });
    try {
        const markedID = f.rows.at(-1)!.id;
        const effortBeforeMarked = (draft: SessionContext) => {
            const at = draft.messages.findIndex((message) => message.id === markedID);
            expect(at).toBeGreaterThanOrEqual(0);
            draft.messages.splice(at, 0, {
                role: "system",
                content: [{ type: "effort", effort: "low", previous: "high" }],
            });
        };
        const before = await f.pass(effortBeforeMarked);
        expect((await f.pass(effortBeforeMarked)).bytes).toBe(before.bytes);
        // The host sends neither again: both rows come before its checkpoint.
        await f.nativeFold(3, 0, "");
        const after = await f.pass();
        expect(
            after.draft.messages.filter((message) =>
                message.content.some((part) => part.type === "effort"),
            ),
        ).toHaveLength(1);
        expect(after.bytes).toBe(before.bytes);
        await f.restart();
        expect((await f.pass()).bytes).toBe(before.bytes);
    } finally {
        await f.cleanup();
    }
}, 60000);
