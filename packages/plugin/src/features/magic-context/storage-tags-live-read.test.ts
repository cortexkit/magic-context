import { expect, test } from "bun:test";
import { Database } from "../../shared/sqlite";
import { contentTagOwnerMessageId } from "../../shared/tag-owner-id";
import { runMigrations } from "./migrations";
import { initializeDatabase } from "./storage-db";
import { getTriggerTagTokenUpperBound, readLiveTags } from "./storage-tags";

interface OwnerRow {
    type: string;
    message_id: string;
    tool_owner_message_id: string | null;
}

/** The query for both statuses that the historian check used before `readLiveTags`. */
function singleQuery(db: Database, sessionId: string, columns: string, floor: number): unknown[] {
    const sql = `SELECT ${columns} FROM tags WHERE session_id = ? AND status IN ('active', 'dropped')`;
    return floor > 0
        ? db.prepare(`${sql} AND tag_number >= ?`).all(sessionId, floor)
        : db.prepare(sql).all(sessionId);
}

/** The sorted owners, as the historian check derives them. */
const ownersOf = (rows: unknown[]) =>
    [
        ...new Set(
            (rows as OwnerRow[]).map((row) =>
                row.type === "tool"
                    ? (row.tool_owner_message_id ?? row.message_id)
                    : contentTagOwnerMessageId(row.message_id),
            ),
        ),
    ].sort();

const BOUND_COLUMNS = `COALESCE(SUM(COALESCE(token_count, 0) + COALESCE(input_token_count, 0) + COALESCE(reasoning_token_count, 0)), 0) AS bound,
    COALESCE(SUM(CASE WHEN token_count IS NULL THEN 1 ELSE 0 END), 0) AS nullCount`;

/** A repeatable sequence of numbers from 0 up to `limit`, without `limit`. */
function randomSource(seed: number): (limit: number) => number {
    let state = seed;
    return (limit) => {
        state = (Math.imul(state, 1_664_525) + 1_013_904_223) >>> 0;
        return Math.floor((state / 2 ** 32) * limit);
    };
}

test("the read of each status gives the sum, null count and owners of the single query", () => {
    const db = new Database(":memory:");
    try {
        initializeDatabase(db);
        runMigrations(db);
        const random = randomSource(1178);
        const insert = db.prepare(
            `INSERT INTO tags(session_id, tag_number, message_id, type, status, byte_size, tool_owner_message_id,
                              token_count, input_token_count, reasoning_token_count)
             VALUES (?, ?, ?, ?, ?, 1, ?, ?, ?, ?)`,
        );
        const tokens = () => (random(4) === 0 ? null : random(5_000));
        const sessions: Array<{ id: string; last: number }> = [{ id: "without-tags", last: 0 }];
        db.transaction(() => {
            for (let s = 0; s < 60; s++) {
                const id = `ses-${s}`;
                let number = random(50);
                for (let count = random(250); count > 0; count--) {
                    number += 1 + random(3);
                    const owner = `msg_${random(80)}`;
                    const type = ["message", "file", "tool"][random(3)];
                    const messageId =
                        type === "tool"
                            ? `call_${number}`
                            : `${owner}${["", ":p0", ":file1"][random(3)]}`;
                    const status = ["active", "dropped", "compacted", null][random(4)];
                    const toolOwner = type === "tool" && random(5) > 0 ? owner : null;
                    insert.run(
                        id,
                        number,
                        messageId,
                        type,
                        status,
                        toolOwner,
                        tokens(),
                        tokens(),
                        tokens(),
                    );
                }
                sessions.push({ id, last: number });
            }
        })();
        const compareAll = () => {
            let comparedOwners = 0;
            for (const { id, last } of sessions) {
                for (const floor of [0, 1, random(last + 1), random(last + 1), last, last + 1]) {
                    expect(getTriggerTagTokenUpperBound(db, id, floor)).toEqual(
                        singleQuery(db, id, BOUND_COLUMNS, floor)[0] as never,
                    );
                    const columns = "type, message_id, tool_owner_message_id";
                    const single = singleQuery(db, id, columns, floor);
                    const live = readLiveTags(db, id, columns, floor);
                    expect(live).toHaveLength(single.length);
                    expect(ownersOf(live)).toEqual(ownersOf(single));
                    comparedOwners += ownersOf(live).length;
                }
            }
            expect(comparedOwners).toBeGreaterThan(1_000);
        };
        compareAll();
        for (const index of [
            "idx_tags_active_session_tag_number",
            "idx_tags_dropped_session_tag_number",
        ]) {
            db.exec(`DROP INDEX ${index}`);
            compareAll();
        }
    } finally {
        db.close();
    }
});
