import { clearRecompStaging } from "../../features/magic-context/compartment-storage";
import {
    applyStrippedPlaceholderDelta,
    getAutoSearchHintDecisions,
    getNoteNudgeAnchors,
    getPersistedNoteNudge,
    getPersistedReasoningWatermark,
    getStrippedPlaceholderIds,
    pruneAutoSearchHintDecisions,
    pruneNoteNudgeAnchors,
    setPersistedReasoningWatermark,
} from "../../features/magic-context/storage-meta-persisted";
import {
    readReplayEnvelope,
    updateReplayDocument,
} from "../../features/magic-context/storage-replay-document";
import {
    getMaxTagNumberBySession,
    normalizeTagSnapshotRow,
} from "../../features/magic-context/storage-tags";
import { repairMissingHistoryBoundary } from "../../hooks/magic-context/history-boundary-repair";
import { clearNoteNudgeTriggerOnly } from "../../hooks/magic-context/note-nudger";
import { HOST_SYSTEM_REPAIR } from "../../hooks/magic-context/served-shape-repair";
import { forgetUnpublishedAutoSearchNoHint } from "../../shared/auto-search-lifecycle";
import { BoundedSessionMap } from "../../shared/bounded-session-map";
import { sessionLog } from "../../shared/logger";
import type { Database } from "../../shared/sqlite";
import { contentTagOwnerMessageId } from "../../shared/tag-owner-id";
import type { V2RevertSuffix, V2StoreReader } from "../store-reader";

const MAX_STAGED_REVERTS = 32;
const MAX_STAGED_SUFFIX_ROWS = 10_000;

// `before` is the `seq` of the last row before the cutoff, read at stage while
// the cutoff still exists: null when the cutoff is the first row, undefined
// when it could not be read.
type StagedRevert = { before?: number | null } & (
    | { cutoff: string; host: string; suffix: V2RevertSuffix }
    | { cutoff: string; unavailable: string }
);

interface CommittedRevert {
    sessionID: string;
    host: string;
    removed: ReadonlySet<string>;
}

export class V2RevertMessageCleanup {
    private readonly staged = new BoundedSessionMap<StagedRevert>(MAX_STAGED_REVERTS);
    private pendingHistory: CommittedRevert[] = [];

    constructor(private readonly openStoreReader: () => V2StoreReader) {}

    captureStageProof(sessionID: string, cutoff: unknown): void {
        this.discardStageProof(sessionID);
        if (typeof cutoff !== "string" || cutoff.length === 0) return;
        try {
            const reader = this.openStoreReader();
            try {
                const suffix = reader.revertSuffix(sessionID, cutoff, MAX_STAGED_SUFFIX_ROWS);
                const before = suffix
                    ? suffix.predecessor.seq
                    : reader.sequenceBefore(sessionID, cutoff);
                this.staged.set(
                    sessionID,
                    suffix
                        ? { cutoff, host: reader.hostIdentity(), suffix, before }
                        : {
                              cutoff,
                              before,
                              unavailable:
                                  "stage did not prove a bounded suffix and retained predecessor",
                          },
                );
            } finally {
                reader.close();
            }
        } catch {
            this.staged.set(sessionID, { cutoff, unavailable: "host store read failed at stage" });
        }
    }

    /**
     * The `seq` of the last row before the staged cutoff, when the stage for
     * `to` was seen: null when the cutoff was the session's first row,
     * undefined when no stage for `to` was seen or it could not be read.
     */
    stagedPredecessor(sessionID: string, to: unknown): number | null | undefined {
        const staged = this.staged.peek(sessionID);
        return staged && staged.cutoff === to ? staged.before : undefined;
    }

    discardStageProof(sessionID: string): void {
        this.staged.delete(sessionID);
    }

    discardAllStageProofs(): void {
        this.staged.clear();
    }

    forgetSession(sessionID: string): void {
        this.discardStageProof(sessionID);
        this.pendingHistory = this.pendingHistory.filter((proof) => proof.sessionID !== sessionID);
    }

    pruneOnCommit(db: Database, sessionID: string, to: unknown, retireHistory: boolean): boolean {
        const staged = this.staged.peek(sessionID);
        this.discardStageProof(sessionID);
        const noteSkippedCleanup = (reason: string): false => {
            sessionLog(sessionID, `committed revert tag cleanup skipped: ${reason}`);
            return false;
        };
        if (!staged) return noteSkippedCleanup("no staged proof");
        if (staged.cutoff !== to)
            return noteSkippedCleanup("commit cutoff differs from staged cutoff");
        if ("unavailable" in staged) return noteSkippedCleanup(staged.unavailable);

        let removed: Set<string> | undefined;
        try {
            const reader = this.openStoreReader();
            try {
                if (reader.hostIdentity() !== staged.host)
                    return noteSkippedCleanup("host database changed");
                removed = reader.removedRevertMessages(sessionID, staged.suffix);
            } finally {
                reader.close();
            }
        } catch {
            return noteSkippedCleanup("host store read failed at commit");
        }
        if (!removed) return noteSkippedCleanup("retained predecessor is not visible at commit");
        if (!removed.size) return noteSkippedCleanup("all staged rows still exist");
        if (retireHistory) {
            // Keep separate bounded proofs: several reverts can commit while
            // another process owns the lease, and each can remove distinct IDs.
            if (this.pendingHistory.length === MAX_STAGED_REVERTS) this.pendingHistory.shift();
            this.pendingHistory.push({ sessionID, host: staged.host, removed });
        }
        pruneMessages(db, sessionID, removed);
        return true;
    }

    retireProvenHistory(db: Database, sessionID: string, reader?: V2StoreReader) {
        const ownProofs = this.pendingHistory.filter((proof) => proof.sessionID === sessionID);
        if (ownProofs.length === 0) return undefined;
        const source = reader ?? this.openStoreReader();
        try {
            const host = source.hostIdentity();
            const current = ownProofs.filter((proof) => proof.host === host);
            this.pendingHistory = this.pendingHistory.filter(
                (proof) => proof.sessionID !== sessionID || proof.host === host,
            );
            if (current.length === 0) return undefined;
            const removed = new Set<string>();
            for (const proof of current) for (const id of proof.removed) removed.add(id);
            const result = repairMissingHistoryBoundary({
                db,
                sessionId: sessionID,
                isInHostStore: (id) => source.sequenceForId(sessionID, id) !== undefined,
                removedByCommittedRevert: removed,
                onRetire: () => () => {
                    clearRecompStaging(db, sessionID);
                    return undefined;
                },
            });
            if (result.kind !== "unresolved") {
                this.pendingHistory = this.pendingHistory.filter(
                    (proof) => proof.sessionID !== sessionID,
                );
            }
            return result.kind === "intact" ? undefined : result;
        } finally {
            if (!reader) source.close();
        }
    }
}

function tagNumbersOfMessages(
    db: Database,
    sessionID: string,
    messageIDs: ReadonlySet<string>,
): number[] {
    const ids = JSON.stringify([...messageIDs]);
    // Name the indexes: with old statistics SQLite can read all tags of the session.
    // A content tag is the message ID, or the message ID with a suffix that starts with ":".
    const rows = db
        .prepare(
            `SELECT t.* FROM json_each(?) AS removed
             CROSS JOIN tags AS t INDEXED BY idx_tags_session_message_id
             WHERE t.session_id = ? AND t.type != 'tool' AND t.message_id = removed.value
             UNION ALL
             SELECT t.* FROM json_each(?) AS removed
             CROSS JOIN tags AS t INDEXED BY idx_tags_session_message_id
             WHERE t.session_id = ? AND t.type != 'tool'
               AND t.message_id >= removed.value || ':' AND t.message_id < removed.value || ';'
             UNION ALL
             SELECT t.* FROM json_each(?) AS removed
             CROSS JOIN tags AS t INDEXED BY idx_tags_pi_fallback_tool_owner
             WHERE t.session_id = ? AND t.type = 'tool'
               AND t.tool_owner_message_id = removed.value`,
        )
        .all(ids, sessionID, ids, sessionID, ids, sessionID);
    // Match exact host owners, never the call ID of an ownerless tool.
    return rows.flatMap((row) => {
        const tag = normalizeTagSnapshotRow(row);
        if (!tag) return [];
        const owner =
            tag.type === "tool" ? tag.toolOwnerMessageId : contentTagOwnerMessageId(tag.messageId);
        return owner && messageIDs.has(owner) ? [tag.tagNumber] : [];
    });
}

function hasStateOfMessages(
    db: Database,
    sessionID: string,
    messageIDs: ReadonlySet<string>,
): boolean {
    const isRemoved = ({ messageId }: { messageId: string }) => messageIDs.has(messageId);
    const trigger = getPersistedNoteNudge(db, sessionID).triggerMessageId;
    return (
        tagNumbersOfMessages(db, sessionID, messageIDs).length > 0 ||
        db
            .prepare(
                "SELECT 1 FROM temporal_decisions WHERE session_id = ? AND message_id IN (SELECT value FROM json_each(?)) LIMIT 1",
            )
            .get(sessionID, JSON.stringify([...messageIDs])) != null ||
        [...getStrippedPlaceholderIds(db, sessionID)].some((id) => messageIDs.has(id)) ||
        getNoteNudgeAnchors(db, sessionID).some(isRemoved) ||
        (trigger !== null && messageIDs.has(trigger)) ||
        getAutoSearchHintDecisions(db, sessionID).some(isRemoved)
    );
}

function pruneMessages(db: Database, sessionID: string, removed: ReadonlySet<string>): void {
    const repairs = readReplayEnvelope(db, sessionID).servedShapeRepair;
    const removedRepairs = Object.keys(repairs ?? {}).filter(
        (key) =>
            key.startsWith(HOST_SYSTEM_REPAIR) && removed.has(key.slice(HOST_SYSTEM_REPAIR.length)),
    );
    const prune = db.transaction(() => {
        const tagNumbers = tagNumbersOfMessages(db, sessionID, removed);
        if (tagNumbers.length) {
            db.prepare(
                "DELETE FROM tags WHERE session_id = ? AND tag_number IN (SELECT value FROM json_each(?))",
            ).run(sessionID, JSON.stringify(tagNumbers));
        }
        db.prepare(
            "DELETE FROM temporal_decisions WHERE session_id = ? AND message_id IN (SELECT value FROM json_each(?))",
        ).run(sessionID, JSON.stringify([...removed]));
        const placeholders = [...getStrippedPlaceholderIds(db, sessionID)].filter((id) =>
            removed.has(id),
        );
        if (placeholders.length)
            applyStrippedPlaceholderDelta(db, sessionID, { remove: placeholders });
        const anchors = getNoteNudgeAnchors(db, sessionID);
        if (anchors.some(({ messageId }) => removed.has(messageId)))
            pruneNoteNudgeAnchors(
                db,
                sessionID,
                new Set(anchors.map(({ messageId }) => messageId).filter((id) => !removed.has(id))),
            );
        const trigger = getPersistedNoteNudge(db, sessionID).triggerMessageId;
        if (trigger && removed.has(trigger)) clearNoteNudgeTriggerOnly(db, sessionID);
        pruneAutoSearchHintDecisions(db, sessionID, removed);
        if (
            removedRepairs.length &&
            !updateReplayDocument(db, sessionID, (doc) => {
                const current = doc.servedShapeRepair as Record<string, unknown> | undefined;
                if (!current) return false;
                for (const key of removedRepairs) delete current[key];
                return true;
            })
        )
            throw new Error("Could not prune reverted host instruction repairs");

        // The watermark describes retained reasoning. The allocation counter is
        // separate and never changes here: a removed tag number stays spent.
        if (tagNumbers.length > 0) {
            const watermark = getPersistedReasoningWatermark(db, sessionID);
            const maxRetained = getMaxTagNumberBySession(db, sessionID);
            if (watermark > maxRetained) setPersistedReasoningWatermark(db, sessionID, maxRetained);
        }
    });
    // Each open folder gets this event. After the first one, usually nothing is left to
    // remove, and the others must not take the write lock.
    if (removedRepairs.length || hasStateOfMessages(db, sessionID, removed)) prune.immediate();
    for (const id of removed) forgetUnpublishedAutoSearchNoHint(sessionID, id);
}
