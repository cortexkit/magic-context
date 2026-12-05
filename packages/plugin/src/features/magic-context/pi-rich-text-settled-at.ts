import type { Database } from "../../shared/sqlite";

/*
 * When a Pi / Oh My Pi session first had a rich-text user row settled by the
 * plugin (Oh My Pi 19.4.2+ builds a user row from the message's `richText`;
 * the plugin's settle step changes those rows, see the Pi plugin's
 * rich-text-rows-pi.ts). Signed thinking stamped before this moment was
 * produced while such rows were still sent in the host's form, so a pass that
 * now settles a row in front of it must release it.
 *
 * Stored as `pi_rich_text_rows_settled_at:<sessionId>` in the existing
 * schema_migrations_meta key/value table, like `retrospective_activity:<id>`
 * (session-activity.ts), so no migration is needed. The value is milliseconds
 * as a decimal string, written before the first pass that settles a rich row,
 * and moved forward by the first settling pass after a replayed request. Read by exact key only; readers of other
 * key families never see it, and builds without this feature never read it.
 * The session-deletion path removes it. A session moved or re-keyed under
 * another id has no value under the new id, so one more release can happen
 * there; that fails toward releasing.
 */
const PREFIX = "pi_rich_text_rows_settled_at:";

export function piRichTextRowsSettledAtKey(sessionId: string): string {
    return `${PREFIX}${sessionId}`;
}

/** The stored moment, or undefined when none (or an unreadable value) is stored. */
export function readPiRichTextRowsSettledAt(db: Database, sessionId: string): number | undefined {
    const row = db
        .prepare("SELECT value FROM schema_migrations_meta WHERE key = ?")
        .get(piRichTextRowsSettledAtKey(sessionId)) as { value: string } | null | undefined;
    const time = Number(row?.value);
    return row && Number.isFinite(time) && time > 0 ? time : undefined;
}

/** Writes the moment once; an existing value is kept. True when a value is stored. */
export function recordPiRichTextRowsSettledAt(
    db: Database,
    sessionId: string,
    time: number,
): boolean {
    if (!sessionId || !Number.isFinite(time) || time <= 0) return false;
    db.prepare(
        "INSERT INTO schema_migrations_meta (key, value) VALUES (?, ?) ON CONFLICT(key) DO NOTHING",
    ).run(piRichTextRowsSettledAtKey(sessionId), String(Math.floor(time)));
    return readPiRichTextRowsSettledAt(db, sessionId) !== undefined;
}

/**
 * Replaces the stored moment with `time`, written whether or not one exists.
 * Used when requests were served with rows unsettled after the first settle
 * (a replayed request), so thinking produced then counts as earlier. True when
 * exactly that value is stored.
 */
export function movePiRichTextRowsSettledAt(
    db: Database,
    sessionId: string,
    time: number,
): boolean {
    if (!sessionId || !Number.isFinite(time) || time <= 0) return false;
    const value = Math.floor(time);
    db.prepare(
        "INSERT INTO schema_migrations_meta (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    ).run(piRichTextRowsSettledAtKey(sessionId), String(value));
    return readPiRichTextRowsSettledAt(db, sessionId) === value;
}

export function deletePiRichTextRowsSettledAt(db: Database, sessionIds: readonly string[]): void {
    if (sessionIds.length === 0) return;
    const placeholders = sessionIds.map(() => "?").join(", ");
    db.prepare(`DELETE FROM schema_migrations_meta WHERE key IN (${placeholders})`).run(
        ...sessionIds.map(piRichTextRowsSettledAtKey),
    );
}
