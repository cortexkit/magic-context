import { expect, test } from "bun:test";
import {
    renderCodeModeCatalog,
    replaceCodeModeCatalog,
} from "./__tests__/code-mode-catalog.fixture";
import { oc2ContextFixture } from "./__tests__/oc2-context.fixture";

type Event = { type: string; data: Record<string, unknown> };
function eventBus() {
    const queue: Array<{ event: Event; handled: () => void }> = [];
    let wake: (() => void) | undefined;
    return {
        emit: (event: Event) =>
            new Promise<void>((handled) => {
                queue.push({ event, handled });
                wake?.();
            }),
        async *stream({ signal }: { signal: AbortSignal }) {
            while (!signal.aborted) {
                const next = queue.shift();
                if (next) {
                    yield next.event;
                    next.handled();
                    continue;
                }
                await new Promise<void>((resolve) => {
                    wake = resolve;
                    signal.addEventListener("abort", resolve, { once: true });
                });
                wake = undefined;
            }
        },
    };
}

test("a revert across a checkpoint does not serve a catalog update the checkpoint had adopted", async () => {
    const bus = eventBus();
    const f = await oc2ContextFixture(33902, {
        area: "revert-adopted-catalog",
        instructions: false,
        temporal: false,
        cacheTtl: "never",
        host: "2.1.0",
        eventStream: bus.stream,
    });
    const code = { notice: "instructions", instructionSources: ["core/codemode"] };
    const oldCatalog = replaceCodeModeCatalog(["OLD_CATALOG"]);
    const newCatalog = replaceCodeModeCatalog(["NEW_CATALOG"]);
    let current = renderCodeModeCatalog(["INITIAL_CATALOG"]);
    const pass = () =>
        f.pass((draft) => {
            draft.model.limit = { context: 302000 };
            draft.system = [
                { type: "text", text: "Base instructions." },
                { type: "text", text: current },
            ];
        });
    const systemTexts = (served: Awaited<ReturnType<typeof f.pass>>) =>
        served.draft.messages
            .filter((message) => message.role === "system")
            .flatMap((message) => message.content.map((part) => part.text ?? ""));
    try {
        f.compartment(4);
        await pass();
        f.respond();
        f.instruction(oldCatalog, code);
        f.user("A turn using the first catalog.", 1000);
        await pass();
        f.respond(1, 260000); // near the window: the next pass may rewrite the prompt
        f.instruction(newCatalog, code);
        f.user("Keep reviewing.", 1000);
        expect(systemTexts(await pass())).toEqual([newCatalog]);
        f.respond();
        f.user("A turn to revert.", 1000);
        const reverted = f.rows.at(-1)!.id;
        f.respond();
        await pass();
        const checkpointID = await f.nativeFold(3, 0, "", "manual");
        current = renderCodeModeCatalog(["NEW_CATALOG"]);
        f.user("Continue after the checkpoint.", 1000);
        await pass(); // retires the newer row and drops the older ID from the stored set
        await bus.emit({
            type: "session.revert.staged",
            data: { sessionID: f.session, revert: { messageID: reverted } },
        });
        f.revertBefore(reverted);
        f.raw.prepare("DELETE FROM session_message WHERE id = ?").run(checkpointID);
        await bus.emit({
            type: "session.revert.committed",
            data: { sessionID: f.session, to: reverted },
        });
        f.user("After the revert.", 1000);
        const served = await f.pass((draft) => {
            draft.model.limit = { context: 302000 };
            draft.messages = f.rows.map((row) => ({
                ...(row.type === "system" ? {} : { id: row.id }),
                role: row.type,
                content: [{ type: "text" as const, text: row.text }],
                ...(row.type === "user" ? { metadata: {} } : {}),
            }));
            draft.system = [
                { type: "text", text: "Base instructions." },
                { type: "text", text: current },
            ];
        });
        expect(JSON.stringify(served.draft.system)).toContain("NEW_CATALOG");
        expect(systemTexts(served)).not.toContain(oldCatalog);
    } finally {
        await f.cleanup();
    }
}, 60000);
