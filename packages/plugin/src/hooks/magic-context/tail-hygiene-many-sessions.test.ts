/// <reference types="bun-types" />

/**
 * The replay snapshot lets a pass skip the comparison and the count of every
 * tail part that did not change. One server serves more than eight sessions in
 * turn, so a limit of eight snapshots removed each one before its next use.
 */

import { afterEach, describe, expect, it, spyOn } from "bun:test";
import type { TagEntry } from "../../features/magic-context/types";
import * as formatting from "./read-session-formatting";
import type { MessageLike } from "./tag-messages";
import { refreshTailHygieneBaseline, type TailHygieneBaseline } from "./tail-hygiene-walk";

function session(
    name: string,
    output = `${name} line`,
): { messages: MessageLike[]; tags: TagEntry[] } {
    const messages: MessageLike[] = [
        { info: { id: `${name}-user`, role: "user" }, parts: [{ type: "text", text: "go" }] },
        {
            info: { id: `${name}-assistant`, role: "assistant" },
            parts: [
                {
                    type: "tool",
                    callID: `${name}-call`,
                    tool: "read",
                    state: { status: "completed", input: { path: name }, output },
                },
            ],
        },
        { info: { id: `${name}-next`, role: "user" }, parts: [{ type: "text", text: "next" }] },
    ];
    const tags: TagEntry[] = [
        {
            tagNumber: 1,
            messageId: `${name}-call`,
            type: "tool",
            status: "active",
            dropMode: "full",
            toolName: "read",
            inputByteSize: 0,
            byteSize: 100,
            reasoningByteSize: 0,
            sessionId: name,
            cavemanDepth: 0,
            toolOwnerMessageId: `${name}-assistant`,
        },
    ];
    return { messages, tags };
}

function pass(
    current: { messages: MessageLike[]; tags: TagEntry[] },
    previous: TailHygieneBaseline | undefined,
    cacheBusting: boolean,
): TailHygieneBaseline {
    return refreshTailHygieneBaseline({
        // A host hands over new objects with the same content on each request.
        messages: JSON.parse(JSON.stringify(current.messages)) as MessageLike[],
        tags: current.tags,
        protectedTagNumbers: new Set(),
        cacheBusting,
        previous,
    });
}

describe("tail hygiene snapshots of many sessions", () => {
    const restores: Array<() => void> = [];
    afterEach(() => {
        for (const restore of restores.splice(0)) restore();
    });

    /** Passes that measured again: only those make a new snapshot and copy the tags. */
    function measuredAgain(run: () => void): number {
        const copies = spyOn(globalThis, "structuredClone");
        restores.push(() => copies.mockRestore());
        run();
        return copies.mock.calls.length;
    }

    it("still has the snapshot of each of 30 sessions at its next request", () => {
        const sessions = Array.from({ length: 30 }, (_, index) => session(`s${index}`));
        const baselines = sessions.map((current) => pass(current, undefined, true));
        expect(
            measuredAgain(() => {
                sessions.forEach((current, index) => {
                    pass(current, baselines[index], false);
                });
            }),
        ).toBe(0);
    });

    it("replays 40 snapshots of 2.4 million characters on the second round", () => {
        const tokenize = spyOn(formatting, "estimateTokens").mockImplementation((text: string) =>
            Math.ceil(text.length / 4),
        );
        restores.push(() => tokenize.mockRestore());
        const names = Array.from({ length: 40 }, (_, index) => `long-${index}`);
        const outputs = names.map((name) => name.padEnd(2_400_000, " source line\n"));
        function round(previous: TailHygieneBaseline[] = []) {
            return names.map((name, index) =>
                refreshTailHygieneBaseline({
                    // Rebuild the containers without serializing 96 MB of immutable strings.
                    ...session(name, outputs[index]),
                    protectedTagNumbers: new Set(),
                    cacheBusting: false,
                    previous: previous[index],
                }),
            );
        }
        const baselines = round();
        expect(measuredAgain(() => round(baselines))).toBe(0);
    });

    it("does not lose a session's snapshot to old snapshots of another session", () => {
        const quiet = session("quiet");
        const quietBaseline = pass(quiet, undefined, true);
        const busy = session("busy");
        let baseline = pass(busy, undefined, true);
        // More new baselines than the store has places.
        for (let turn = 0; turn < 150; turn += 1) baseline = pass(busy, baseline, true);
        expect(measuredAgain(() => pass(quiet, quietBaseline, false))).toBe(0);
    });

    it("does not count a snapshot that is gone against the size of the store", () => {
        const quiet = session("quiet");
        const quietBaseline = pass(quiet, undefined, true);
        // Together these snapshots would be well over the 128 MiB of the store.
        const large = session("large", "one line of output\n".repeat(60_000));
        let baseline = pass(large, undefined, true);
        for (let turn = 0; turn < 150; turn += 1) baseline = pass(large, baseline, true);
        expect(measuredAgain(() => pass(quiet, quietBaseline, false))).toBe(0);
    });
});
