import { expect, spyOn, test } from "bun:test";
import { getOverflowState } from "../../features/magic-context/storage-meta-persisted";
import * as tokenizer from "../../hooks/magic-context/read-session-formatting";
import { largePngBase64 } from "./__tests__/large-png.fixture";
import { drainLastGoodSaves, oc2ContextFixture } from "./__tests__/oc2-context.fixture";
import { V2ContextRefusal } from "./refusal";
import type { SessionContext } from "./types";

const model = "covered-history";
const limit = { context: 20_000, output: 1_024 };
const question = "What changed?";

async function run(images: string[], ask: boolean) {
    const f = await oc2ContextFixture(1229, {
        area: "generate-covered-history",
        appVersion: "2.6.7",
        model,
        limit,
        instructions: false,
        temporal: false,
        listModels: () => [
            {
                id: model,
                modelID: model,
                providerID: "openai",
                package: "@opencode/ai/providers/openai",
                limit,
                capabilities: { input: ["text", "image"] },
            },
        ],
    });
    const interrupt = spyOn(f.hostSession, "interrupt");
    const set = spyOn(f.hostStorage, "set");
    try {
        f.respondStored({
            content: [
                {
                    type: "tool",
                    id: "call-read",
                    name: "read",
                    state: {
                        status: "completed",
                        input: {},
                        content: [
                            { type: "text", text: "historical tool output. ".repeat(8000) },
                            ...images.map((uri) => ({ type: "file", mime: "image/png", uri })),
                        ],
                    },
                },
            ],
        });
        f.compartment(f.rows.length - 1);
        f.user("Continue.", 1000);
        let prefixLength = 0;
        const { draft: main } = await f.pass((draft) => {
            prefixLength = draft.messages.length;
        });
        const first = JSON.stringify(main);
        expect(first).toContain("Review history 0");
        expect(first).not.toContain("historical tool output");
        expect(first).not.toContain("image/png");
        await f.httpReply(main, 200);
        await drainLastGoodSaves();

        const state = () => ({
            changes: f.db.prepare("SELECT total_changes() AS n").get(),
            rawChanges: f.raw.prepare("SELECT total_changes() AS n").get(),
            hostWrites: set.mock.calls.length,
            recovery: getOverflowState(f.db, f.session),
        });
        async function sideQuestion(active: boolean) {
            const before = state();
            expect(before.recovery.needsEmergencyRecovery).toBe(false);
            let tail: SessionContext["messages"] = [];
            const side = await f.generate(question, (raw) => {
                // The host's side request must not supply the expected system or tools.
                raw.system = [{ text: "Raw side prompt" }];
                raw.tools = {};
                tail = structuredClone(raw.messages.slice(prefixLength));
            });
            expect(tail.map((m) => m.role)).toEqual(active ? ["assistant", "tool"] : []);
            expect(side.system).toEqual(main.system);
            expect(side.tools).toEqual(main.tools);
            expect(side.messages).toEqual([
                ...main.messages,
                ...tail,
                { role: "user", content: [{ type: "text", text: question }] },
            ]);
            // Even a replay hit must refuse a genuinely oversized question locally.
            if (active && images.length === 1) {
                const oversized = f.generate("What changed? ".repeat(20_000));
                await expect(oversized).rejects.toBeInstanceOf(V2ContextRefusal);
            }
            expect(interrupt).not.toHaveBeenCalled();
            expect(state()).toEqual(before);
            expect(JSON.stringify(main)).toBe(first);
        }

        if (ask) await sideQuestion(false);
        f.respondWithTool({ name: "read", input: { path: "live" }, output: "Live tool result" });

        // Stop the real next context pass before it can publish a new replay prefix.
        const entered = Promise.withResolvers<void>();
        const release = Promise.withResolvers<void>();
        const preload = tokenizer.preloadTokenizer;
        const gate = spyOn(tokenizer, "preloadTokenizer").mockImplementationOnce(async () => {
            entered.resolve();
            await release.promise;
            return preload();
        });
        const pending = f.pass();
        try {
            expect(await Promise.race([entered.promise, pending])).toBeUndefined();
            if (ask) await sideQuestion(true);
        } finally {
            release.resolve();
            gate.mockRestore();
            await pending;
        }
        const { draft: active } = await pending;
        await f.httpReply(active, 200);
        f.respond();
        f.user("Next turn.", 1000);
        const { draft: next } = await f.pass();
        expect(interrupt).not.toHaveBeenCalled();
        return [first, JSON.stringify(active), JSON.stringify(next)];
    } finally {
        set.mockRestore();
        interrupt.mockRestore();
        await f.cleanup();
    }
}

test("#1229: side questions replay covered PNG history without changing the running or next turn", async () => {
    // Four real PNGs cross the default 128 MiB replay record cap; the managed request stays small.
    const png = (i: number) => `data:image/png;base64,${largePngBase64(i)}`;
    const one = [png(0)];
    const control = await run(one, false);
    expect(await run(one, true)).toEqual(control);
    expect(await run([...one, png(1), png(2), png(3)], true)).toEqual(control);
}, 30_000);
