import { expect, spyOn, test } from "bun:test";
import { createCtxExpandTools } from "../../tools/ctx-expand/tools";
import { stopV2ArchiveReader } from "../../tools/ctx-expand/v2-archive-reader";
import { IMPORTED_MC_SUMMARY } from "../imported-compaction";
import { V2StoreReader } from "../store-reader";
import { oc2ContextFixture } from "./__tests__/oc2-context.fixture";
import type { SessionContext } from "./types";

for (const imported of [false, true]) {
    test(`plain range recovery preserves served request bytes ${imported ? "with" : "without"} a converted marker`, async () => {
        const f = await oc2ContextFixture(imported ? 76142 : 76143, {
            area: "expand-converted-request",
            instructions: false,
            temporal: false,
            cacheTtl: "never",
        });
        const rangeRead = spyOn(V2StoreReader.prototype, "expandMessageRange");
        try {
            f.raw.exec(`UPDATE session_message SET seq = seq * 10;
                CREATE TABLE message(id TEXT PRIMARY KEY, session_id TEXT, data TEXT);
                CREATE TABLE part(id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT,
                                  time_created INTEGER, data TEXT);`);
            const id = "converted-user";
            if (imported) {
                f.raw
                    .prepare("INSERT INTO session_message VALUES (?,?,'compaction',15,0,0,?)")
                    .run(
                        id,
                        f.session,
                        JSON.stringify({ status: "completed", summary: IMPORTED_MC_SUMMARY }),
                    );
            }
            f.compartment(5);
            const hostWindow = (draft: SessionContext) => {
                if (imported) {
                    draft.messages.splice(0, 2, f.checkpointMessage(id, IMPORTED_MC_SUMMARY, ""));
                }
            };
            await f.pass(hostWindow);
            const before = await f.httpReply((await f.pass(hostWindow)).draft, 200);
            const expand = createCtxExpandTools({ db: f.db }).ctx_expand;
            const ctx = { sessionID: f.session } as never;
            const plainBefore = await expand.execute({ start: 1, end: 3 }, ctx);
            expect(plainBefore).toContain("Messages 1-3 (3 messages,");

            const recovered = "Preserve the original benchmark inputs.";
            f.raw
                .prepare("INSERT INTO message VALUES (?,?,?)")
                .run(id, f.session, '{"role":"user"}');
            f.raw
                .prepare("INSERT INTO part VALUES (?,?,?,?,?)")
                .run(
                    "part-legacy",
                    id,
                    f.session,
                    1,
                    JSON.stringify({ type: "text", text: recovered }),
                );
            const plainAfter = await expand.execute({ start: 1, end: 3 }, ctx);
            if (imported) expect(plainAfter).toEndWith(`\nU: ${recovered}`);
            else expect(plainAfter).toBe(plainBefore);

            const after = await f.httpReply((await f.pass(hostWindow)).draft, 200);
            expect(after).toEqual(before);
            expect(after.toString()).not.toContain(recovered);
            expect(rangeRead).not.toHaveBeenCalled();
        } finally {
            rangeRead.mockRestore();
            await stopV2ArchiveReader();
            await f.cleanup();
        }
    }, 30_000);
}
