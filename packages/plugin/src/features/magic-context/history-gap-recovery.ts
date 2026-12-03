import type { Database } from "../../shared/sqlite";
import { ensureSessionMetaRow } from "./storage-meta-shared";

const STATE = `CASE WHEN json_valid(deferred_execute_state)
    AND json_type(deferred_execute_state) = 'object' THEN deferred_execute_state ELSE '{}' END`;
const PATH = "$.historyGapRecovery";
const MARK = `json_extract(${STATE}, '${PATH}')`;
const MARK_ID = `json_extract(${STATE}, '${PATH}.id')`;
const CHECKED_AT = `json_extract(${STATE}, '${PATH}.checkedAt')`;

export interface HistoryGapMark {
    id: string;
    endOrdinal: number;
    checkedAt?: number;
    inspectedCount?: number;
    admittedRuns?: number;
    failureCountAtAdmission?: number;
}

export interface HistoryGapAdmission {
    id: string;
    checkedAt: number;
    admittedRuns: number;
    failureCount: number;
}

interface SummaryCoverage {
    id: number;
    sequence: number;
    endOrdinal: number;
    messageId: string | null;
}

export function readSummaryCoverage(db: Database, sessionId: string): SummaryCoverage | null {
    return (
        (db
            .prepare(`SELECT id, sequence, end_message AS endOrdinal, end_message_id AS messageId
        FROM compartments WHERE session_id = ? AND rebase_status != 'unresolved'
        ORDER BY end_message DESC, sequence DESC LIMIT 1`)
            .get(sessionId) as SummaryCoverage | undefined) ?? null
    );
}

/** Mark only messages that a summary used to cover and no summary now covers.
 * Call under the same writer transaction as the change. On a new projection,
 * numbers are not comparable; the retained summary's identity is the proof. */
export function markHistoryGapAfterCoverageChange(
    db: Database,
    sessionId: string,
    before: SummaryCoverage | null,
    projectionChanged = false,
): boolean {
    if (!before) return false;
    const after = readSummaryCoverage(db, sessionId);
    if (projectionChanged && after && before.messageId && before.messageId === after.messageId) {
        if (before.endOrdinal !== after.endOrdinal) {
            const pending = readHistoryGapMark(db, sessionId);
            // Compare against the old coordinates first, so renumbering cannot
            // revive a mark an intervening publication already spent.
            if (pending && pending.endOrdinal < before.endOrdinal) {
                clearHistoryGapMark(db, sessionId, pending.id);
            } else if (pending && pending.endOrdinal === before.endOrdinal) {
                db.prepare(`UPDATE session_meta SET deferred_execute_state = json_set(${STATE}, '${PATH}.endOrdinal', ?)
                    WHERE session_id = ? AND ${MARK_ID} = ?`).run(
                    after.endOrdinal,
                    sessionId,
                    pending.id,
                );
            }
        }
        return false;
    }
    // An unresolved row still narrates its range, and the historian still starts
    // after it. Only retiring the old summary can open a gap to summarize.
    if (db.prepare("SELECT 1 FROM compartments WHERE id = ?").get(before.id)) return false;
    if (after) {
        if (before.messageId && before.messageId === after.messageId) return false;
        if (projectionChanged) {
            if (after.sequence > before.sequence) return false;
        } else if (after.endOrdinal >= before.endOrdinal) return false;
    }
    ensureSessionMetaRow(db, sessionId);
    const mark: HistoryGapMark = { id: crypto.randomUUID(), endOrdinal: after?.endOrdinal ?? -1 };
    db.prepare(`UPDATE session_meta SET deferred_execute_state = json_set(${STATE}, '${PATH}', json(?))
        WHERE session_id = ?`).run(JSON.stringify(mark), sessionId);
    return true;
}

export function settleHistoryGapAfterReplacement(
    db: Database,
    sessionId: string,
    before: SummaryCoverage | null,
    published: boolean,
): void {
    if (!markHistoryGapAfterCoverageChange(db, sessionId, before) && published) {
        clearPublishedHistoryGapMark(db, sessionId);
    }
}

export function readHistoryGapMark(db: Database, sessionId: string): HistoryGapMark | null {
    const row = db
        .prepare(`SELECT ${MARK} AS mark FROM session_meta WHERE session_id = ?`)
        .get(sessionId) as { mark: unknown } | undefined;
    if (typeof row?.mark !== "string" || !row.mark.startsWith("{")) return null;
    const mark = JSON.parse(row.mark) as HistoryGapMark;
    return typeof mark.id === "string" && Number.isInteger(mark.endOrdinal) ? mark : null;
}

/** A check can clear only the shrink it inspected, even after a concurrent write. */
export function clearHistoryGapMark(db: Database, sessionId: string, expected: string): void {
    db.prepare(`UPDATE session_meta SET deferred_execute_state = json_remove(${STATE}, '${PATH}')
        WHERE session_id = ? AND ${MARK_ID} = ?`).run(sessionId, expected);
}

/**
 * Clears the mark only when the stored summaries now reach past the end the
 * shrink left. A `/ctx-recomp` that rebuilt only an earlier range also
 * publishes, without covering any of the stretch the mark is for.
 */
export function clearPublishedHistoryGapMark(db: Database, sessionId: string): void {
    const mark = readHistoryGapMark(db, sessionId);
    if (!mark) return;
    const coverage = readSummaryCoverage(db, sessionId);
    if (coverage && coverage.endOrdinal > mark.endOrdinal)
        clearHistoryGapMark(db, sessionId, mark.id);
}

/** Reserve the check before inspecting history, so two processes cannot both take the same slot. */
export function claimHistoryGapCheck(
    db: Database,
    sessionId: string,
    mark: HistoryGapMark,
    now: number,
    inspectedCount: number,
): boolean {
    return (
        db
            .prepare(`UPDATE session_meta SET deferred_execute_state = json_set(${STATE},
          '${PATH}.checkedAt', ?, '${PATH}.inspectedCount', ?)
        WHERE session_id = ? AND ${MARK_ID} = ? AND ${CHECKED_AT} IS ?`)
            .run(now, inspectedCount, sessionId, mark.id, mark.checkedAt ?? null).changes > 0
    );
}

/** An inspection that found no window does not count as a run. */
export function recordHistoryGapAdmission(
    db: Database,
    sessionId: string,
    admission: HistoryGapAdmission,
): boolean {
    return (
        db
            .prepare(`UPDATE session_meta SET deferred_execute_state = json_set(${STATE},
          '${PATH}.admittedRuns', ?, '${PATH}.failureCountAtAdmission', ?)
        WHERE session_id = ? AND ${MARK_ID} = ? AND ${CHECKED_AT} = ?`)
            .run(
                admission.admittedRuns,
                admission.failureCount,
                sessionId,
                admission.id,
                admission.checkedAt,
            ).changes > 0
    );
}
