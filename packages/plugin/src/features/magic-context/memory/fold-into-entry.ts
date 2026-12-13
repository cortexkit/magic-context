import type { Database } from "../../../shared/sqlite";
import { queueMemoryMutation } from "../storage-memory-mutation-log";
import { computeNormalizedHash } from "./normalize-hash";
import { isUniqueConstraintError, updateMemoryContent } from "./storage-memory";
import type { MemoryCategory } from "./types";

/**
 * The marker that separates folded facts inside one entry. A line starting
 * with it is a fact appended by `memory.fold_into_category_entry`.
 */
export const FOLDED_FACT_PREFIX = "■ ";

/** True when `entry` already carries `fact` as a folded line. */
export function hasFoldedFact(entry: string, fact: string): boolean {
    const needle = `\n${FOLDED_FACT_PREFIX}${fact.trim()}`;
    return entry.startsWith(`${FOLDED_FACT_PREFIX}${fact.trim()}`) || entry.includes(needle);
}

/**
 * Append a fact to an existing entry (the project's one memory per category)
 * instead of inserting a row. Idempotent: a fact the entry already carries is
 * not appended again. Runs in the caller's transaction and queues an "update"
 * mutation so m[1]'s `<memory-updates>` surfaces the changed entry — without
 * that, a folded fact never reaches any session's prompt (its id is below the
 * new-memories watermark).
 *
 * @returns the entry id when folded (including when the fact was already
 *   present), null when `entry` is null (caller inserts).
 */
export function foldFactIntoEntry(
    db: Database,
    entry: { id: number; content: string; expiresAt?: number | null },
    projectPath: string,
    category: MemoryCategory,
    fact: string,
    factExpiresAt?: number | null,
): number | null {
    if (!entry) return null;
    if (hasFoldedFact(entry.content, fact)) return entry.id;
    const folded = `${entry.content}\n${FOLDED_FACT_PREFIX}${fact.trim()}`;
    // A folded fact lives as long as its entry does, so the entry must outlive
    // the fact's own TTL: keep the later of the two expiry dates (null = never
    // expires). Otherwise curate could archive the entry while the fact is fresh.
    if (factExpiresAt != null) {
        const current = entry.expiresAt ?? null;
        if (current != null && current < factExpiresAt) {
            db.prepare("UPDATE memories SET expires_at = ? WHERE id = ?").run(
                factExpiresAt,
                entry.id,
            );
        }
    }
    // The folded text may collide with another row's hash in this category (a
    // previous merge produced exactly this text). That must not discard the
    // historian's whole publish transaction: fall back to a row of its own.
    try {
        updateMemoryContent(db, entry.id, folded, computeNormalizedHash(folded));
    } catch (error) {
        if (isUniqueConstraintError(error)) return null;
        throw error;
    }
    queueMemoryMutation(db, {
        projectPath,
        mutationType: "update",
        targetMemoryId: entry.id,
        category,
        newContent: folded,
    });
    return entry.id;
}
