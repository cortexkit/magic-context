import {
    getPendingOps,
    getTagsByNumbers,
    removePendingOp,
    updateTagStatus,
} from "../../features/magic-context/storage";
import { raiseRewriteEpoch } from "../../features/magic-context/storage-unserved-rewrite";
import { getErrorMessage } from "../../shared/error-message";
import { sessionLog } from "../../shared/logger";
import type { Database } from "../../shared/sqlite";

export function executeFlush(db: Database, sessionId: string, options: FlushOptions = {}): string {
    return executeFlushCounted(db, sessionId, options).message;
}

interface FlushOptions {
    deferToTransform?: boolean;
    onToolDrops?: (tagNumbers: readonly number[]) => void;
}

/** executeFlush, also reporting how many queued drops it saved. */
export function executeFlushCounted(
    db: Database,
    sessionId: string,
    { deferToTransform, onToolDrops }: FlushOptions = {},
): { message: string; dropped: number } {
    try {
        const pendingOps = getPendingOps(db, sessionId);

        if (pendingOps.length === 0) {
            return { message: "No pending operations to flush.", dropped: 0 };
        }

        // Only the transform knows whether dropping this tool would edit messages
        // before signed thinking. Leave the tag active until that check admits it.
        if (deferToTransform)
            return {
                message: `Queued ${pendingOps.length} pending operations for the next admitted materialization.`,
                dropped: 0,
            };

        let dropped = 0;

        const toolDrops = db
            .transaction(() => {
                // Read status under the same writer lock as the update so an already
                // dropped row cannot be mistaken for a newly flushed one.
                const toolDrops = onToolDrops
                    ? getTagsByNumbers(
                          db,
                          sessionId,
                          pendingOps.map((op) => op.tagId),
                      )
                          .filter((tag) => tag.type === "tool" && tag.status === "active")
                          .map((tag) => tag.tagNumber)
                    : [];
                for (const op of pendingOps) {
                    updateTagStatus(db, sessionId, op.tagId, "dropped");
                    removePendingOp(db, sessionId, op.tagId);
                    dropped++;
                }
                // The drops are saved now, but only an in-memory signal says the
                // next pass must rewrite, and a restart loses it. Record in the
                // same transaction that no served request carries them yet, so
                // the next pass rebuilds and releases kept signed thinking.
                if (dropped > 0) raiseRewriteEpoch(db, sessionId);
                return toolDrops;
            })
            .immediate();
        if (toolDrops.length > 0) onToolDrops?.(toolDrops);

        const parts: string[] = [];
        if (dropped > 0) parts.push(`${dropped} dropped`);

        return {
            message: `Flushed: ${parts.join(", ")}. Changes take effect on next message.`,
            dropped,
        };
    } catch (error) {
        sessionLog(sessionId, "ctx-flush failed:", error);
        return {
            message: `Error: Failed to flush context operations. ${getErrorMessage(error)}`,
            dropped: 0,
        };
    }
}
