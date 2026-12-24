import { expect, test } from "bun:test";
import { oc2ContextFixture } from "./__tests__/oc2-context.fixture";
import type { SessionContext } from "./types";

const wire = ({ model, system, messages, tools }: SessionContext) =>
    JSON.stringify({ model, system, messages, tools });

test("main and side requests across a host cut, edit, and undo", async () => {
    const f = await oc2ContextFixture(1189, { area: "replay-anchor-lifecycle", temporal: false });
    const question = "What changed in this session?";
    const main = async () => (await f.pass()).draft;
    const side = async (served?: SessionContext) => {
        const draft = await f.generate(question);
        const last = draft.messages.at(-1);
        if (!last) throw new Error("Missing the side question");
        expect(last).toEqual({ role: "user", content: [{ type: "text", text: question }] });
        if (served) {
            expect(wire(draft)).toBe(wire({ ...served, messages: [...served.messages, last] }));
        }
        return draft;
    };
    try {
        await side(await main());
        f.compartment(4);
        await main();
        await f.fold(3);
        await side();
        expect(f.sessionLogs().at(-1)).toContain("generate replay apply skipped:");

        f.respond();
        f.user("The next user message is editable.", 1000);
        const editID = f.rows.at(-1)!.id;
        await side(await main());
        const edited = "The host edited the user message.";
        f.edit(editID, edited);
        expect(wire(await side())).toContain(edited);
        expect(f.sessionLogs().at(-1)).toContain("history-mismatch");

        f.respond();
        f.user("The host will undo this request.", 1000);
        const undoID = f.rows.at(-1)!.id;
        await side(await main());
        f.revertBefore(undoID);
        const reverted = await side();
        expect(wire(reverted)).not.toContain("The host will undo this request.");
        expect(f.sessionLogs().at(-1)).toContain("anchor-not-found");
    } finally {
        await f.cleanup();
    }
}, 60_000);
