import { expect, spyOn, test } from "bun:test";
import { addNote, getTagsBySession, updateSessionMeta } from "../../features/magic-context/storage";
import { recordOverflowDetected } from "../../features/magic-context/storage-meta-persisted";
import * as incremental from "../../hooks/magic-context/compartment-runner-incremental";
import * as checkpointRide from "../../hooks/magic-context/host-checkpoint-ride";
import { forgetInMemorySlot, getInMemorySlot } from "../../hooks/magic-context/lkg-slot";
import { onNoteTrigger } from "../../hooks/magic-context/note-nudger";
import {
    hasPendingMaterializationOrigin,
    requestPendingMaterialization,
} from "../../hooks/magic-context/pending-materialization";
import { oc2ContextFixture } from "./__tests__/oc2-context.fixture";

const refusal = JSON.stringify({ error: { name: "ContextOverflowError", message: "refused" } });

/**
 * After a provider size refusal, OpenCode 2 drops old tool output first and
 * waits for its historian only when the result does not fit. The historian's
 * model call is held open, so a pass that waits stays pending.
 */
test.each([
    ["is sent at once when the drop makes it fit", 1_000, "sent", 6],
    ["waits when even dropping every tool output is not enough", 92_000, "waiting", 0],
] as const)(
    "OpenCode 2: the first message after a size refusal %s",
    async (_, systemTokens, outcome, dropped) => {
        const fixture = await oc2ContextFixture(1205, {
            area: "drop-before-historian-wait",
            instructions: false,
            temporal: false,
            cacheTtl: "never",
            historian: true,
            limit: { context: 100_000, input: 90_000 },
        });
        let release: () => void = () => {};
        const held = new Promise<void>((resolve) => {
            release = resolve;
        });
        // The run starts in the background, a moment after the pass goes on.
        let started: () => void = () => {};
        const historianStarted = new Promise<void>((resolve) => {
            started = resolve;
        });
        const historian = spyOn(incremental, "runCompartmentAgent").mockImplementation(() => {
            started();
            return held;
        });
        try {
            await fixture.pass();
            fixture.setSystem(" the".repeat(systemTokens));
            fixture.user("Inspect the reports.", 1000);
            for (let n = 0; n < 6; n++)
                fixture.respondWithTool(
                    {
                        name: "bash",
                        input: { command: `step ${n}` },
                        output: `output-${n} ${" the".repeat(15_000)}`,
                    },
                    100,
                );
            fixture.user("Go on.", 1000);
            const before = await fixture.pass();
            await fixture.httpReply(before.draft, 400, refusal);
            // The host's failed-step event arms recovery; the fixture has no events.
            const { providerID, id } = before.draft.model;
            recordOverflowDetected(
                fixture.db,
                fixture.session,
                undefined,
                `${providerID}/${id}`,
                "provider_overflow",
            );
            fixture.user("Continue.", 1000);
            const seen = fixture.sessionLogs().length;
            let finished = false;
            const waiting = async () => {
                while (!finished) {
                    await new Promise((resolve) => setTimeout(resolve, 5));
                    if (
                        fixture
                            .sessionLogs()
                            .slice(seen)
                            .some((line) => line.includes("transform: blocking at "))
                    )
                        return "waiting";
                }
                return "finished";
            };
            const pass = fixture.attempt().finally(() => {
                finished = true;
            });
            const first = await Promise.race([
                pass.then(({ error }) => (error === undefined ? "sent" : `refused: ${error}`)),
                waiting(),
            ]);
            expect(first).toBe(outcome);
            const logs = fixture.sessionLogs().slice(seen).join("\n");
            expect(logs.includes("sending without waiting for the compartment agent")).toBe(
                outcome === "sent",
            );
            const droppedNow = getTagsBySession(fixture.db, fixture.session).filter(
                (tag) => tag.type === "tool" && tag.status === "dropped",
            ).length;
            if (dropped === 0) expect(droppedNow).toBe(0);
            else expect(droppedNow).toBeGreaterThan(0);
            await historianStarted;
            expect(historian).toHaveBeenCalledTimes(1);
            release();
            await pass;
            expect(historian).toHaveBeenCalledTimes(1);
        } finally {
            release();
            historian.mockRestore();
            await fixture.cleanup();
        }
    },
    60_000,
);

/**
 * When the drop is not enough, the pass runs a second time. Everything the first
 * attempt added must be in the request once: the summarized history, the
 * instruction rows it covers, time markers, a note reminder and compressed text.
 * The next pass starts from the host's messages again and repeats these bytes.
 * The second attempt must also find what the first one settled without being
 * sent: a /compact that came with the refusal, and the hidden creation times
 * without which no last good request is saved.
 */
test.each([
    ["on", true, 1206],
    ["off", false, 1207],
] as const)(
    "OpenCode 2: a pass that waits after the drop serves one preparation of the host's messages (time markers %s)",
    async (_, temporal, seed) => {
        const f = await oc2ContextFixture(seed, {
            area: "drop-before-historian-wait",
            temporal,
            cacheTtl: "never",
            historian: true,
            limit: { context: 100_000, input: 90_000 },
            configOverrides: { caveman_text_compression: { enabled: true, min_chars: 100 } },
        });
        let release: () => void = () => {};
        const held = new Promise<void>((resolve) => {
            release = resolve;
        });
        let summarized = 0;
        const historian = spyOn(incremental, "runCompartmentAgent").mockImplementation(
            async (deps) => {
                await held;
                f.compartment(summarized);
                updateSessionMeta(f.db, f.session, { compartmentInProgress: false });
                deps.onCompartmentStatePublished?.(f.session);
            },
        );
        const begin = checkpointRide.beginHostCheckpointPass;
        let pending: Set<string> | undefined;
        /** Whether the /compact was still pending when each attempt's last phase began. */
        const compactPending: boolean[] = [];
        const attempts = spyOn(checkpointRide, "beginHostCheckpointPass").mockImplementation(
            (session, sessions) => {
                pending = sessions;
                compactPending.push(
                    hasPendingMaterializationOrigin(sessions, session, "host_compaction"),
                );
                begin(session, sessions);
            },
        );
        try {
            await f.pass();
            // The first summary covers an instruction row.
            f.compartment(f.rows.findIndex((row, index) => index > 8 && row.type === "assistant"));
            // Only the next summary can take this prompt off the request.
            f.user(`Inspect the reports.${" the".repeat(88_000)}`, 600_000);
            summarized = f.rows.length;
            for (let n = 0; n < 6; n++)
                f.respondWithTool(
                    {
                        name: "bash",
                        input: { command: `step ${n}` },
                        output: `output-${n} ${" the".repeat(15_000)}`,
                    },
                    100,
                );
            f.user("Go on.", 600_000);
            const before = await f.pass();
            await f.httpReply(before.draft, 400, refusal);
            const { providerID, id } = before.draft.model;
            recordOverflowDetected(
                f.db,
                f.session,
                undefined,
                `${providerID}/${id}`,
                "provider_overflow",
            );
            addNote(f.db, "session", { sessionId: f.session, content: "Check the cache report." });
            onNoteTrigger(f.db, f.session, "commit_detected");
            f.user("Continue.", 600_000);
            requestPendingMaterialization(pending!, f.session, "host_compaction");
            checkpointRide.noteHostCheckpointCommit(f.session, {
                changed: true,
                previousCoverage: null,
            });
            compactPending.length = 0;
            forgetInMemorySlot(f.session);
            const waited = f.attempt();
            release();
            const { draft, error, logs } = await waited;
            expect(error).toBeUndefined();
            expect(logs.join("\n")).toContain("the emergency drop alone is not enough");
            expect(compactPending).toEqual([true, true]);
            // The attempt that was sent settled it.
            expect(hasPendingMaterializationOrigin(pending!, f.session, "host_compaction")).toBe(
                false,
            );
            expect(getInMemorySlot(f.session)).toBeDefined();
            // Two attempts edited these messages; each addition is here once.
            const served = JSON.stringify(draft.messages);
            const times = (text: string) => served.split(text).length - 1;
            expect(times("<session-history>")).toBe(1);
            expect(times("Review history 0")).toBe(1);
            expect(times("Check the cache report.")).toBe(1);
            expect(times("Today's date is now: day 2.")).toBe(1);
            expect(times("<!-- +10m -->\\nContinue.")).toBe(temporal ? 1 : 0);
            expect(
                getTagsBySession(f.db, f.session).some((tag) => (tag.cavemanDepth ?? 0) > 0),
            ).toBe(true);
            f.respond(1, 20_000);
            const next = await f.pass();
            expect(JSON.stringify(next.draft.messages.slice(0, draft.messages.length))).toBe(
                JSON.stringify(draft.messages),
            );
        } finally {
            release();
            attempts.mockRestore();
            historian.mockRestore();
            await f.cleanup();
        }
    },
    60_000,
);
