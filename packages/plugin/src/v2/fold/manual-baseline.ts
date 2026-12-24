import { commitStagedHeadColumns } from "../../features/magic-context/storage-meta-shared";
import {
    recordHostCheckpointHead,
    stagingHeadWrite,
} from "../../features/magic-context/storage-unserved-rewrite";
import {
    type HostCheckpointCommit,
    type ServedHead,
    servedHeadChanged,
} from "../../hooks/magic-context/host-checkpoint-ride";
import type { Database } from "../../shared/sqlite";

type MetaRow = Record<string, string | number | Uint8Array | null>;

const text = (value: string | number | Uint8Array | null | undefined): string | null =>
    value == null
        ? null
        : typeof value === "string"
          ? value
          : Buffer.from(value as Uint8Array).toString("utf8");

/** The history head a session_meta row serves: m[0], m[1] and the mural image. */
const headOf = (row: MetaRow): ServedHead => ({
    m0Text: text(row.cached_m0_bytes),
    m1Text: text(row.cached_m1_bytes),
    muralDataUrl: (row.cached_m0_mural_data_url as string | null | undefined) ?? null,
});

/** Render with the normal materializer, but publish its cache only after host admission. */
export function stageManualBaseline(db: Database, sessionID: string, render: () => string) {
    const read = () =>
        db.prepare("SELECT * FROM session_meta WHERE session_id = ?").get(sessionID) as Record<
            string,
            string | number | Uint8Array | null
        >;
    const before = read();
    const columns = Object.keys(before).filter(
        (key) =>
            key.startsWith("cached_m0_") ||
            key.startsWith("cached_m1_") ||
            key === "memory_block_count" ||
            key === "memory_block_ids",
    );
    const update = db.prepare(
        `UPDATE session_meta SET ${columns.map((key) => `${key} = ?`).join(", ")} WHERE session_id = ?`,
    );
    const restore = (row: typeof before) =>
        update.run(...columns.map((key) => row[key] ?? null), sessionID);
    let summary: string;
    let staged: typeof before;
    let committed = false;
    try {
        // The staged render is put back below and committed later, so it
        // raises nothing; the commit raises when it changes the head.
        summary = stagingHeadWrite(sessionID, render);
        staged = read();
    } finally {
        // No await occurs between the materializer's commit and this restoration,
        // so another callback cannot observe a baseline without an admitted fold.
        restore(before);
    }
    /** Committing serves other head bytes than earlier requests carried. */
    const headChanged = servedHeadChanged(headOf(before), headOf(staged));
    const previousCoverage =
        before.cached_m0_bytes == null
            ? -1
            : ((before.cached_m0_max_compartment_seq as number | null) ?? null);
    return {
        summary,
        headChanged,
        boundaryID: staged.cached_m0_last_baseline_end_message_id as string | null,
        commit() {
            // Do not overwrite cache metadata changed while host storage yielded.
            if (
                !commitStagedHeadColumns(db, sessionID, columns, staged, before, () => {
                    if (headChanged) recordHostCheckpointHead(db, sessionID, previousCoverage);
                })
            )
                throw new Error("Manual compaction baseline changed during admission");
            committed = true;
        },
        /**
         * What the commit did to the head the provider last saw: the persisted
         * pair before it is what every earlier request served or committed.
         * Nothing changed when the commit never ran.
         */
        headCommit(): HostCheckpointCommit {
            return { changed: committed && headChanged, previousCoverage };
        },
    };
}
