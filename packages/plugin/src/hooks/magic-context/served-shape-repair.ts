import {
    readReplayEnvelope,
    updateReplayDocument,
} from "../../features/magic-context/storage-replay-document";
import type { Database } from "../../shared/sqlite";
import { isAssistantTextEmptyAfterLegacyTagCleanup } from "./tag-content-primitives";
import type { MessageLike } from "./tag-messages";

type TextDecision = { index: number; text: string };
type Candidate = TextDecision & { requiresPermission?: boolean };
type Decisions = Record<string, TextDecision[]>;
const sources = new WeakMap<MessageLike["info"], Candidate[]>();
export const HOST_SYSTEM_REPAIR = "\0mc-host-system:";

/** Remember source slots before tagging or inline stripping can erase their provenance. */
export function markServedShapeRepair(
    info: MessageLike["info"],
    parts: TextDecision[],
    requiresPermission = false,
): void {
    const merged = new Map((sources.get(info) ?? []).map((part) => [part.index, part]));
    for (const part of parts) merged.set(part.index, { ...part, requiresPermission });
    if (merged.size) sources.set(info, [...merged.values()]);
}

function parseDecisions(value: unknown): Decisions {
    if (value === undefined) return {};
    if (!value || typeof value !== "object" || Array.isArray(value))
        throw new Error("Invalid served-shape replay decisions");
    for (const entries of Object.values(value)) {
        if (
            !Array.isArray(entries) ||
            entries.some(
                (entry) =>
                    !entry ||
                    !Number.isSafeInteger(entry.index) ||
                    entry.index < 0 ||
                    typeof entry.text !== "string" ||
                    !entry.text.trim(),
            )
        )
            throw new Error("Invalid served-shape text decision");
    }
    return value as Decisions;
}

function readDecisions(db: Database, sessionID: string): Decisions {
    return parseDecisions(readReplayEnvelope(db, sessionID).servedShapeRepair);
}

/** Only undecided parts with positive prior-empty evidence originate a rebuild. */
export function prepareServedShapeRepair(
    db: Database,
    sessionID: string,
    messages: MessageLike[],
    readPreviouslyServed?: () => readonly unknown[] | null,
    snapshot?: { servedShapeRepair?: unknown },
    hostSystem?: {
        stripped: ReadonlySet<string>;
        legacyText(id: string, index: number, raw: string, repaired: boolean): string | undefined;
        neutralize(message: MessageLike): void;
    },
) {
    let decisions = snapshot
        ? parseDecisions(snapshot.servedShapeRepair)
        : readDecisions(db, sessionID);
    const collectPending = (): Record<string, Candidate[]> => {
        const pending: Record<string, Candidate[]> = {};
        for (const message of messages) {
            const id = message.info.id;
            if (typeof id !== "string") continue;
            const candidates = (sources.get(message.info) ?? []).filter(
                ({ index }) => !decisions[id]?.some((part) => part.index === index),
            );
            if (candidates.length) pending[id] = candidates;
        }
        return pending;
    };
    const pending = collectPending();
    const hostRows = new Map<
        MessageLike,
        { key: string; raw: unknown[]; repair: TextDecision[] }
    >();
    if (hostSystem) {
        for (const message of messages) {
            const id = message.info.hostSystemID;
            if (typeof id !== "string") continue;
            const key = `${HOST_SYSTEM_REPAIR}${id}`;
            const raw = message.parts.slice();
            const repair: TextDecision[] = [];
            for (const [index, value] of raw.entries()) {
                const part = value as { type?: string; text?: string } | undefined;
                if (part?.type !== "text" || typeof part.text !== "string" || !part.text.trim())
                    continue;
                const repaired = decisions[key]?.some((entry) => entry.index === index) === true;
                const old = hostSystem.legacyText(id, index, part.text, repaired);
                if (old !== undefined && (old !== part.text || hostSystem.stripped.has(id))) {
                    repair.push({ index, text: part.text });
                    message.parts[index] = { ...part, text: old };
                }
            }
            if (repair.length) {
                if (hostSystem.stripped.has(id)) hostSystem.neutralize(message);
                hostRows.set(message, { key, raw, repair });
                Object.defineProperty(message.info, "hostSystemLegacyShape", {
                    value: true,
                    configurable: true,
                });
            }
        }
    }
    // An unseen suffix gets its first representation without invalidating a
    // prefix. Only positive evidence of an old empty slot authorizes a rebuild.
    let previouslyServed: readonly unknown[] | null = null;
    try {
        const evidence = Object.keys(pending).length ? readPreviouslyServed?.() : null;
        if (Array.isArray(evidence)) previouslyServed = evidence;
    } catch {
        // Unreadable previously served messages cannot authorize a prior-empty repair.
    }
    const provenUnserved = new Set<string>();
    let needsRebuild = false;
    for (const id of Object.keys(pending)) {
        if (!previouslyServed) continue;
        const matches = previouslyServed.filter((value): value is MessageLike => {
            if (!value || typeof value !== "object") return false;
            const message = value as Partial<MessageLike>;
            return message.info?.id === id;
        });
        if (!matches.length) provenUnserved.add(id);
        const previous = matches.length === 1 ? matches[0] : undefined;
        needsRebuild ||=
            previous !== undefined &&
            Array.isArray(previous.parts) &&
            pending[id].some(({ index }) => {
                const part = previous.parts[index] as { type?: string; text?: string } | undefined;
                return part?.type === "text" && part.text === "";
            });
    }
    return {
        pending: Object.keys(pending).length > 0,
        needsRebuild,
        get messageIDs() {
            return new Set(Object.keys(decisions));
        },
        hostRows,
        hasHostRepairs: Object.keys(decisions).some((key) => key.startsWith(HOST_SYSTEM_REPAIR)),
        commitHostRows(visibleIDs: ReadonlySet<string>): void {
            if (
                !updateReplayDocument(db, sessionID, (doc) => {
                    const current = parseDecisions(doc.servedShapeRepair);
                    let changed = false;
                    for (const key of Object.keys(current)) {
                        if (
                            key.startsWith(HOST_SYSTEM_REPAIR) &&
                            !visibleIDs.has(key.slice(HOST_SYSTEM_REPAIR.length))
                        ) {
                            delete current[key];
                            changed = true;
                        }
                    }
                    for (const { key, repair } of hostRows.values()) {
                        if (current[key] || !visibleIDs.has(key.slice(HOST_SYSTEM_REPAIR.length)))
                            continue;
                        current[key] = repair;
                        changed = true;
                    }
                    if (changed) {
                        doc.version = 2;
                        doc.servedShapeRepair = current;
                    }
                    return changed;
                })
            )
                throw new Error("Could not persist served host instruction repair");
        },
        apply(allowed: boolean): number {
            const eligible: Decisions = {};
            for (const [id, candidates] of Object.entries(collectPending())) {
                const parts = candidates
                    .filter(
                        ({ requiresPermission }) =>
                            allowed ||
                            (!requiresPermission && !needsRebuild && provenUnserved.has(id)),
                    )
                    .map(({ index, text }) => ({ index, text }));
                if (parts.length) eligible[id] = parts;
            }
            if (Object.keys(eligible).length) {
                if (
                    !updateReplayDocument(db, sessionID, (doc) => {
                        doc.version = 2;
                        const current = parseDecisions(doc.servedShapeRepair);
                        for (const [id, parts] of Object.entries(eligible)) {
                            current[id] = [
                                ...(current[id] ?? []),
                                ...parts.filter(
                                    ({ index }) =>
                                        !current[id]?.some((part) => part.index === index),
                                ),
                            ];
                        }
                        doc.servedShapeRepair = current;
                        return true;
                    })
                )
                    throw new Error("Could not persist served-shape repair");
                // Replay the CAS winner, never an uncommitted local choice.
                decisions = readDecisions(db, sessionID);
            }
            let changed = 0;
            for (const message of messages) {
                const id = message.info.id;
                if (typeof id !== "string") continue;
                for (const decision of decisions[id] ?? []) {
                    const part = message.parts[decision.index] as
                        | { type?: string; text?: string }
                        | undefined;
                    if (part?.type !== "text") continue;
                    // An intentional drop/compression wins over a text-slot repair.
                    if (
                        typeof part.text !== "string" ||
                        !isAssistantTextEmptyAfterLegacyTagCleanup(part.text)
                    )
                        continue;
                    if (part.text !== decision.text) {
                        part.text = decision.text;
                        changed++;
                    }
                }
            }
            return changed;
        },
    };
}
