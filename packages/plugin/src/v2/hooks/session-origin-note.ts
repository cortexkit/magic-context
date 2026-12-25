import { HOST_ORIGIN_NOTE_REPLAY_PREFIX } from "../../hooks/magic-context/host-served-rows";
import { loadPersistedLkgInputIds } from "../../hooks/magic-context/lkg-persist";
import { getSlot } from "../../hooks/magic-context/lkg-slot";
import type { Database } from "../../shared/sqlite";
import type { V2Message } from "./types";

const NOTE_PREFIX = "[From session ";
const originNoteText = (id: string) =>
    `${NOTE_PREFIX}${id} — respond normally here, do not reply back unless asked]`;

function sessionOriginID(metadata: unknown): unknown {
    if (typeof metadata !== "object" || metadata === null || !("sessionOrigin" in metadata))
        return undefined;
    const origin = metadata.sessionOrigin;
    return typeof origin === "object" && origin !== null && "sessionID" in origin
        ? origin.sessionID
        : undefined;
}

/** The host inserts this carrier immediately before the stored user row. */
export function sessionOriginNoteOwner(
    note: V2Message,
    next: V2Message | undefined,
): string | undefined {
    if (
        note.role !== "user" ||
        note.id !== undefined ||
        note.metadata !== undefined ||
        next?.role !== "user" ||
        typeof next.id !== "string" ||
        next.id.length === 0 ||
        note.content.length !== 1
    )
        return undefined;
    const part = note.content[0];
    if (
        part?.type !== "text" ||
        typeof part.text !== "string" ||
        !part.text.startsWith(NOTE_PREFIX)
    )
        return undefined;
    const id = part.text.slice(NOTE_PREFIX.length).split(" ", 1)[0];
    if (!id || /\s/u.test(id) || originNoteText(id) !== part.text) return undefined;
    if (next.metadata !== undefined && sessionOriginID(next.metadata) !== id) return undefined;
    return next.id;
}

/**
 * Puts a note back in front of a row restored from the store, where only the origin in
 * the row's metadata is kept. Releases before this one restored such rows without it.
 * So a row that the saved request carried without its note stays without it. Any other
 * row went out with its note, or has not been sent in this session yet (a new fork).
 */
export function restoreSessionOriginNotes(db: () => Database, session: string) {
    let ids: Set<string> | undefined;
    return (messages: V2Message[]): V2Message[] => {
        const owner = messages[0];
        if (owner?.role !== "user" || !owner.id) return messages;
        const sessionID = sessionOriginID(owner.metadata);
        // OpenCode puts no note in front of a row whose origin is not a session id.
        if (typeof sessionID !== "string" || !sessionID.startsWith("ses")) return messages;
        ids ??= new Set(getSlot(session)?.inputIdSeq ?? loadPersistedLkgInputIds(db(), session));
        if (ids.has(owner.id) && !ids.has(`${HOST_ORIGIN_NOTE_REPLAY_PREFIX}${owner.id}`))
            return messages;
        return [
            {
                role: "user",
                content: [{ type: "text", text: originNoteText(sessionID) }],
            },
            ...messages,
        ];
    };
}
