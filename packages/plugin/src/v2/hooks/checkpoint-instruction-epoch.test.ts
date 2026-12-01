import { expect, test } from "bun:test";
import { oc2ContextFixture } from "./__tests__/oc2-context.fixture";

const options = {
    area: "checkpoint-instruction-epoch",
    instructions: false,
    temporal: false,
    cacheTtl: "never",
};
const update = { notice: "instructions", instructionSources: ["core/instructions"] };

test("a completed host checkpoint retires only marked updates from its older epoch on a rebuild", async () => {
    for (const [seed, kind] of ["automatic", "manual"].entries()) {
        const f = await oc2ContextFixture(11500 + seed, options);
        try {
            f.compartment(4);
            f.setSystem("The active working language is English.");
            const older = "The instructions changed: the active working language is French.";
            const newer = "The instructions changed: the active working language is German.";
            const unmarked = "Carry over this unmarked migration notice.";
            const malformed = "This notice names no instruction source.";
            const postCut = "The instructions changed: the active working language is Spanish.";
            f.instruction(older, update);
            f.instruction(newer, {
                ...update,
                instructionSources: ["core/instructions", "api/policy"],
            });
            f.instruction(unmarked);
            f.instruction(malformed, { ...update, instructionSources: [] });
            f.user("Continue the review.", 1000);
            const before = await f.pass();
            for (const text of [older, newer, unmarked, malformed])
                expect(before.bytes).toContain(text);

            await f.nativeFold(3, 0, "", kind === "manual" ? "manual" : undefined);
            f.setSystem("The active working language is German.");
            f.instruction(postCut, update);
            f.user("Continue after the checkpoint.", 1000);
            const after = await f.pass();
            expect(after.logs).toContainEqual(
                expect.stringContaining("rewrite permission: allowed=true"),
            );
            expect(after.bytes).toContain("The active working language is German.");
            for (const text of [unmarked, malformed, postCut]) expect(after.bytes).toContain(text);
            for (const text of [older, newer]) expect(after.bytes).not.toContain(text);

            await f.restart();
            expect((await f.pass()).bytes).toBe(after.bytes);
        } finally {
            await f.cleanup();
        }
    }
}, 60000);
