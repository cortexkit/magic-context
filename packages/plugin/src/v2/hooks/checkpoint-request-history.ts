import { bindNativeRowID, nativeRowID } from "../fold/native-replay";
import { controlKey, effortPart, rememberedControlKey } from "../fold/native-replay-v3";
import { isCheckpointNote, withRecordedHead } from "../fold/summary";
import type { V2StoreReader } from "../store-reader";
import type { V2LkgCheckpointHead } from "./lkg-system";
import { HEAD_IDS } from "./payload";
import type { SessionContext, V2Message } from "./types";

/**
 * After a host fold the request starts with the host's checkpoint message in
 * place of the history head message (m[0]): the summary inside the checkpoint
 * is replaced by the head's text, and the head's other parts move to the
 * second head message. Returns whether it applied; it needs the head message
 * in the draft. `head.checkpoint` is used as the served message.
 */
export function applyCheckpointHead(draft: SessionContext, head: V2LkgCheckpointHead): boolean {
    const { checkpoint, submitted } = head;
    const first = draft.messages.find((message) => message.id === HEAD_IDS[0]);
    const baseline = first?.content.find((part) => part.type === "text")?.text;
    if (typeof baseline !== "string") {
        // If the request has no history head to replace, the checkpoint still
        // needs to carry the earlier conversation. Prepend its recorded head.
        draft.messages.unshift(withRecordedHead(checkpoint, submitted, head.head));
        return true;
    }
    for (const part of checkpoint.content)
        if (part.type === "text" && typeof part.text === "string") {
            // A function replacement keeps `$&`, `$'` and the like in the head literal.
            part.text = part.text.replace(
                `<summary>\n${submitted}\n</summary>`,
                () => `<summary>\n${baseline}\n</summary>`,
            );
        }
    const volatile = draft.messages.find((message) => message.id === HEAD_IDS[1]);
    if (volatile && first)
        volatile.content.push(...first.content.filter((part) => part.type !== "text"));
    draft.messages.splice(
        0,
        draft.messages.length,
        checkpoint,
        ...draft.messages.filter((message) => message !== first),
    );
    return true;
}

/**
 * A checkpoint with a real summary can carry earlier history. A checkpoint
 * containing only Magic Context's fixed note needs a recorded head instead.
 */
export function servableCarrier(stored: string, head: string | undefined): boolean {
    return !isCheckpointNote(stored) || head !== undefined;
}

export function bindKeptInstructionCoordinates(
    messages: readonly V2Message[],
    incoming: V2Message | undefined,
    reader: Pick<V2StoreReader, "instructionRowsThrough" | "latestSequence" | "sequencesForIds">,
    sessionID: string,
): ReturnType<V2StoreReader["instructionRowsThrough"]> {
    const rows = reader.instructionRowsThrough(sessionID, reader.latestSequence(sessionID));
    const visible = (message: V2Message) => message !== incoming && !effortPart(message);
    const ids = new Set<string>();
    for (const message of messages) {
        if (!visible(message)) continue;
        const id = nativeRowID(message);
        if (id) ids.add(id);
    }
    const sequences = reader.sequencesForIds(sessionID, [...ids]);
    let previous: number | undefined;
    let pending: V2Message[] = [];
    const matches = (message: V2Message | undefined, row: (typeof rows)[number] | undefined) =>
        message?.role === "system" &&
        message.content.length === 1 &&
        message.content[0]?.type === "text" &&
        message.content[0].text === row?.data.text;
    const bindRow = (message: V2Message, row: (typeof rows)[number]) => {
        bindNativeRowID(message, row.id, row.seq);
        // The same message object can appear again later in the walk, now with an id.
        sequences.set(row.id, row.seq);
    };
    const bind = (next?: number) => {
        if (!pending.length) return;
        const candidates = rows.filter(
            (row) =>
                (previous === undefined || row.seq > previous) &&
                (next === undefined || row.seq < next),
        );
        // Kept history is an ordered suffix. Between two visible source IDs it
        // is contiguous; at its leading edge use the suffix before the next ID.
        // The text only verifies that structural alignment, never defines identity.
        const selected =
            previous === undefined
                ? candidates.slice(-pending.length)
                : next === undefined
                  ? candidates.slice(0, pending.length)
                  : candidates;
        if (
            selected.length === pending.length &&
            selected.every((row, index) => matches(pending[index], row))
        ) {
            selected.forEach((row, index) => {
                const message = pending[index];
                if (message) bindRow(message, row);
            });
        } else {
            // A hole (rows a native fold retired) breaks that window. Then bind
            // only a row every order-preserving text match places on the same
            // candidate: its earliest and latest placements agree. Rows with
            // equal text elsewhere in the window, or no match, stay unbound.
            const earliest: number[] = [];
            let at = 0;
            for (const message of pending) {
                while (at < candidates.length && !matches(message, candidates[at])) at++;
                earliest.push(at++);
            }
            const latest: number[] = [];
            at = candidates.length - 1;
            for (let index = pending.length - 1; index >= 0; index--) {
                while (at >= 0 && !matches(pending[index], candidates[at])) at--;
                latest[index] = at--;
            }
            if (earliest.every((position) => position < candidates.length))
                pending.forEach((message, index) => {
                    const row = candidates[earliest[index]];
                    if (row && earliest[index] === latest[index]) bindRow(message, row);
                });
        }
        pending = [];
    };
    for (const message of messages) {
        if (!visible(message)) continue;
        const id = nativeRowID(message);
        const seq = id ? sequences.get(id) : undefined;
        if (seq !== undefined) {
            bind(seq);
            previous = seq;
        } else if (!id && message.role === "system") pending.push(message);
    }
    bind();
    return rows;
}

function controlSuffixKeys(
    messages: readonly V2Message[],
    skip?: V2Message,
): Map<V2Message, string> {
    const keys = new Map<V2Message, string>();
    let before: string | undefined;
    let occurrence = 0;
    for (let index = messages.length - 1; index >= 0; index--) {
        const message = messages[index];
        if (!message || message === skip) continue;
        const part = effortPart(message);
        if (part) {
            if (before)
                keys.set(
                    message,
                    JSON.stringify({
                        before,
                        occurrence: occurrence++,
                        effort: part.effort,
                        previous: part.previous,
                    }),
                );
        } else {
            before = nativeRowID(message);
            occurrence = 0;
        }
    }
    return keys;
}

export function restoreNativeCheckpointInput(
    messages: readonly V2Message[],
    incoming: V2Message,
    restored: readonly V2Message[],
    reader: V2StoreReader,
    sessionID: string,
): V2Message[] {
    bindKeptInstructionCoordinates(messages, incoming, reader, sessionID);
    const present = new Set(messages.flatMap((message) => nativeRowID(message) ?? []));
    const currentControls = new Map<string, number>();
    const currentSuffixKeys = controlSuffixKeys(messages, incoming);
    const restoredSuffixKeys = controlSuffixKeys(restored);
    const leadingControls = new Set<string>();
    let after: string | undefined;
    for (const message of messages) {
        const part = effortPart(message);
        if (part) {
            // At the kept suffix's leading edge the left source row is hidden.
            // Align controls backwards from the next source row instead, so equal
            // controls at different positions remain distinct occurrences.
            const suffixKey = currentSuffixKeys.get(message);
            if (!after && suffixKey) {
                leadingControls.add(suffixKey);
                continue;
            }
            const key = controlKey({
                after,
                effort: part.effort as string | undefined,
                previous: part.previous as string | undefined,
            });
            currentControls.set(key, (currentControls.get(key) ?? 0) + 1);
        } else if (message !== incoming && nativeRowID(message)) after = nativeRowID(message);
    }
    const hidden = restored.filter((message) => {
        const suffixKey = restoredSuffixKeys.get(message);
        if (suffixKey && leadingControls.delete(suffixKey)) return false;
        const key = rememberedControlKey(message);
        const count = key ? (currentControls.get(key) ?? 0) : 0;
        if (key && count > 0) {
            currentControls.set(key, count - 1);
            return false;
        }
        const id = nativeRowID(message);
        return !id || !present.has(id);
    });
    const at = messages.indexOf(incoming);
    return [...messages.slice(0, at), ...hidden, ...messages.slice(at + 1)];
}
