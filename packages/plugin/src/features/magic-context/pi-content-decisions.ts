import type { Database } from "../../shared/sqlite";
import { ensureSessionMetaRow } from "./storage-meta-shared";

const PREFIX = "pi-content-replay-v1:";
export const PI_CONTENT_DECISION_LIMIT = 4096;
/**
 * Extra room only `tag-identity-recurring` records may use once the ledger is
 * full. Pi records at most one per tag identity that came back after its one
 * repair, so this bounds a rare diagnostic without evicting replay choices.
 */
export const PI_IDENTITY_RECURRENCE_ALLOWANCE = 64;
export type PiContentDecisionKind =
    | "reminder-strip"
    | "seam-temporal-strip"
    | "tool-reminder-cutoff"
    | "tag-identity-repair-once"
    | "tag-identity-repair-pending"
    | "tag-identity-rebuild-failed"
    | "tag-identity-recurring";

export function encodePiContentDecision(kind: PiContentDecisionKind, messageId: string): string {
    return PREFIX + JSON.stringify([kind, messageId]);
}

export function decodePiContentDecision(value: string): [PiContentDecisionKind, string] | null {
    if (!value.startsWith(PREFIX)) return null;
    try {
        const pair: unknown = JSON.parse(value.slice(PREFIX.length));
        if (
            Array.isArray(pair) &&
            pair.length === 2 &&
            (pair[0] === "reminder-strip" ||
                pair[0] === "seam-temporal-strip" ||
                pair[0] === "tool-reminder-cutoff" ||
                pair[0] === "tag-identity-repair-once" ||
                pair[0] === "tag-identity-repair-pending" ||
                pair[0] === "tag-identity-rebuild-failed" ||
                pair[0] === "tag-identity-recurring") &&
            typeof pair[1] === "string" &&
            pair[1].length > 0
        )
            return [pair[0], pair[1]];
    } catch {
        // Malformed records are never instructions to strip text.
    }
    return null;
}

function readEntries(raw: string | null): string[] {
    if (!raw) return [];
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed) || !parsed.every((value) => typeof value === "string")) {
        throw new Error("Invalid persisted Pi content decision set");
    }
    return parsed;
}

export function getPiContentDecisions(db: Database, sessionId: string): Set<string> {
    const row = db
        .prepare(
            "SELECT merged_reasoning_stripped_ids AS decisions FROM session_meta WHERE session_id = ?",
        )
        .get(sessionId) as { decisions: string | null } | undefined;
    return new Set(
        readEntries(row?.decisions ?? null).filter(
            (value) => decodePiContentDecision(value) !== null,
        ),
    );
}

/**
 * Releases up to 0.49.155 sent a Pi tool result that was only injected text (a
 * `<system-reminder>`) without its text, with the arguments of its call replaced
 * by the same `§N§` label, and saved no decision to do so. A
 * `tool-reminder-cutoff` record holds the highest tag number such a release may
 * have sent that way; its value is a tag number, not a message id. The first
 * record is the highest tag when the session was first continued by a release
 * that keeps the text, and "0" is added once a rebuild has let the text back
 * in. Records are only ever added, so the lowest one is current. Undefined
 * means the session has no record yet.
 */
export function readToolReminderCutoff(decisions: Iterable<string>): number | undefined {
    let cutoff: number | undefined;
    for (const entry of decisions) {
        const decision = decodePiContentDecision(entry);
        if (decision?.[0] !== "tool-reminder-cutoff") continue;
        const value = Number(decision[1]);
        if (Number.isSafeInteger(value) && value >= 0) cutoff = Math.min(cutoff ?? value, value);
    }
    return cutoff;
}

/** Persist before changing bytes. A full ledger declines new cleanup rather than evicting live replay choices. */
export function freezePiContentDecision(
    db: Database,
    sessionId: string,
    kind: PiContentDecisionKind,
    messageId: string,
): boolean {
    try {
        ensureSessionMetaRow(db, sessionId);
        const entry = encodePiContentDecision(kind, messageId);
        return db
            .transaction(() => {
                for (let attempt = 0; attempt < 5; attempt++) {
                    const row = db
                        .prepare(
                            "SELECT merged_reasoning_stripped_ids AS decisions FROM session_meta WHERE session_id = ?",
                        )
                        .get(sessionId) as { decisions: string | null };
                    const current = readEntries(row.decisions);
                    if (current.includes(entry)) return true;
                    // Tags survive compartment projection; only actual deletion invalidates a choice.
                    const ownsTag = db.prepare(
                        "SELECT 1 FROM tags WHERE session_id = ? AND message_id = ? LIMIT 1",
                    );
                    const ownsMessage = db.prepare(
                        "SELECT 1 FROM tags WHERE session_id = ? AND message_id >= ? AND message_id < ? LIMIT 1",
                    );
                    const kept = current.filter((value) => {
                        const decision = decodePiContentDecision(value);
                        return (
                            !decision ||
                            decision[0] === "tool-reminder-cutoff" ||
                            decision[0] === "tag-identity-repair-once" ||
                            decision[0] === "tag-identity-repair-pending" ||
                            decision[0] === "tag-identity-rebuild-failed" ||
                            decision[0] === "tag-identity-recurring" ||
                            !!(decision[0] === "seam-temporal-strip"
                                ? ownsMessage.get(sessionId, `${decision[1]}:p`, `${decision[1]}:q`)
                                : ownsTag.get(sessionId, decision[1]))
                        );
                    });
                    // A session holds at most two cutoffs, so they are never declined.
                    const limit =
                        kind === "tool-reminder-cutoff"
                            ? Number.POSITIVE_INFINITY
                            : kind === "tag-identity-recurring"
                              ? PI_CONTENT_DECISION_LIMIT + PI_IDENTITY_RECURRENCE_ALLOWANCE
                              : PI_CONTENT_DECISION_LIMIT;
                    if (
                        kept.filter((value) => decodePiContentDecision(value) !== null).length >=
                        limit
                    )
                        return false;
                    kept.push(entry);
                    const result = db
                        .prepare(
                            "UPDATE session_meta SET merged_reasoning_stripped_ids = ? WHERE session_id = ? AND merged_reasoning_stripped_ids IS ?",
                        )
                        .run(JSON.stringify(kept), sessionId, row.decisions);
                    if (result.changes > 0) return true;
                }
                return false;
            })
            .immediate();
    } catch (error) {
        // No caller changes served bytes until this durable decision succeeds.
        if (/database (?:table )?is locked|sqlite_(busy|locked)/i.test(String(error))) return false;
        throw error;
    }
}
