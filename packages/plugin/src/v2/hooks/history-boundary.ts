import { clearRecompStaging } from "../../features/magic-context/compartment-storage";
import {
    type HistoryBoundaryRepair,
    repairMissingHistoryBoundary,
} from "../../hooks/magic-context/history-boundary-repair";
import { rendersCompartmentHistory } from "../../hooks/magic-context/transform";
import { storedSubagentMode } from "../../plugin/subagent-tool-policy";
import { sessionLog } from "../../shared/logger";
import type { Database } from "../../shared/sqlite";
import type { V2StoreReader } from "../store-reader";

/**
 * Check the history boundary against the host store before a pass restores or
 * trims against it, and re-anchor it when the store proves it gone. Absence is
 * proven only by the store answering "no such row" for a session it holds rows
 * for; a session the store has no rows for proves nothing. A failed check never
 * blocks the turn: the pass goes on as before, and the request-size guard in
 * the transform still stops an untrimmed request that would not fit.
 */
export function checkHistoryBoundary(
    db: Database,
    reader: Pick<V2StoreReader, "earliestSequence" | "sequenceForId">,
    sessionID: string,
): HistoryBoundaryRepair | undefined {
    try {
        const storeHasSession = reader.earliestSequence(sessionID) !== undefined;
        return repairMissingHistoryBoundary({
            db,
            sessionId: sessionID,
            isInHostStore: (messageId) =>
                storeHasSession ? reader.sequenceForId(sessionID, messageId) !== undefined : null,
            onRetire: () => () => {
                clearRecompStaging(db, sessionID);
                return undefined;
            },
        });
    } catch (error) {
        sessionLog(sessionID, "history boundary check failed; continuing without repair", error);
        return undefined;
    }
}

export function newBaselineStartAfter(
    db: Database,
    reader: Pick<V2StoreReader, "earliestSequence" | "sequenceForId">,
    sessionID: string,
    cached: { id: string | null; hasBytes: number } | null,
    compactionOff: boolean,
): string | null | undefined {
    if (cached?.id != null) return undefined;
    // The managed hook resolves the session mode before restoring history. An
    // unknown mode cannot prove that this pass will render the summary head.
    const isSubagent = storedSubagentMode(db, sessionID);
    if (isSubagent === undefined || !rendersCompartmentHistory(isSubagent, compactionOff))
        return undefined;
    // A frozen null boundary covers nothing. Give the transform all the rows;
    // only a refresh that actually renders new history may then trim them.
    if (cached?.hasBytes)
        return reader.earliestSequence(sessionID) === undefined ? undefined : null;
    const newest = db
        .prepare(
            "SELECT end_message_id AS id, rebase_status AS status FROM compartments WHERE session_id = ? ORDER BY sequence DESC LIMIT 1",
        )
        .get(sessionID) as { id: string | null; status: string } | null;
    // No summary at all is different from a summary with no usable end ID.
    // Only the former proves that the new history head will cover no rows.
    if (!newest && reader.earliestSequence(sessionID) !== undefined) return null;
    if (
        newest?.id &&
        newest.status !== "unresolved" &&
        reader.sequenceForId(sessionID, newest.id) !== undefined
    )
        return newest.id;
    return undefined;
}
