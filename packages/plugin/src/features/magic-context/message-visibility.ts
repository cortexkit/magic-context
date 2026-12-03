import type { Database } from "../../shared/sqlite";
import { TEXT_TAG_IDENTITY_MARKER } from "../../shared/tag-owner-id";

function partDropSql(
    session: string,
    id: string,
    prefix: string,
    type: "message" | "file",
    validSuffix: (suffix: string) => string,
): string {
    // Seek the exact family before validating the remaining suffix: a different
    // message ID can start with the same bytes and include another colon.
    const next =
        prefix.slice(0, -1) + String.fromCharCode(prefix.charCodeAt(prefix.length - 1) + 1);
    const suffix = `substr(t.message_id, length(${id}) + ${prefix.length + 1})`;
    return `EXISTS (SELECT 1 FROM tags AS t INDEXED BY idx_tags_session_message_id
        WHERE t.session_id = ${session} AND t.message_id >= ${id} || '${prefix}'
          AND t.message_id < ${id} || '${next}' AND t.type = '${type}' AND t.status = 'dropped'
          AND (${validSuffix(suffix)}))`;
}

const numericSuffix = (suffix: string) => `${suffix} <> '' AND ${suffix} NOT GLOB '*[^0-9]*'`;

function textDropSql(session: string, id: string): string {
    return `EXISTS (SELECT 1 FROM tags AS t INDEXED BY idx_tags_session_message_id
            WHERE t.session_id = ${session} AND t.message_id = ${id} AND t.status = 'dropped'
              AND t.type = 'message')
        OR ${partDropSql(session, id, ":p", "message", numericSuffix)}
        OR ${partDropSql(
            session,
            id,
            TEXT_TAG_IDENTITY_MARKER,
            "message",
            (suffix) =>
                `${suffix} GLOB '[0-9a-f]*:[0-9a-f]*:o[0-9]*' AND ${suffix} NOT GLOB '*[^0-9a-f:o]*'
              AND length(${suffix}) - length(replace(${suffix}, ':', '')) = 2`,
        )}`;
}

function unresolvedCoverageSql(session: string, start: string, end: string): string {
    return `EXISTS (SELECT 1 FROM compartments AS unresolved
        WHERE unresolved.session_id = ${session} AND unresolved.rebase_status = 'unresolved'
          AND unresolved.start_message <= ${end} AND unresolved.end_message >= ${start})`;
}

function visibleSql(
    session: string,
    ordinal: string,
    lastSummaryEnd: string,
    dropped: string,
): string {
    return `CASE WHEN ${ordinal} <= ${lastSummaryEnd} THEN 0
        WHEN ${unresolvedCoverageSql(session, ordinal, ordinal)} THEN 1 ELSE NOT (${dropped}) END`;
}

export function liveTailRangeTouchesUnresolvedCoverage(
    db: Database,
    sessionId: string,
    start: number,
    end: number,
    lastSummaryEnd: number,
): boolean {
    // Restore the original refusal only for a wholly live range touching old
    // coordinates. A straddling range still clamps to the resolved prefix;
    // without a resolved summary, the original read remains unclamped.
    if (lastSummaryEnd < 0 || start <= lastSummaryEnd) return false;
    // The renderer reads contiguous ranges. One valid drop outside the old
    // coordinates cannot make the rest of an overlapping range safe to open.
    return !!db
        .prepare(`SELECT 1 WHERE ${unresolvedCoverageSql("?", "?", "?")}`)
        .get(sessionId, end, start);
}

/** Search indexes only text, so a non-text drop cannot make its snippet hidden.
 * A text drop makes a message recoverable, not only terms in its dropped part.
 * SQL expressions come from the calling query, never from tool arguments. */
export function messageTextVisibleInRequestSql(
    session: string,
    id: string,
    ordinal: string,
    lastSummaryEnd: string,
): string {
    return visibleSql(session, ordinal, lastSummaryEnd, textDropSql(session, id));
}

/** Range expansion can recover non-text parts as well, so any saved drop counts. */
export function messageVisibleInRequestSql(
    session: string,
    id: string,
    ordinal: string,
    lastSummaryEnd: string,
): string {
    return visibleSql(
        session,
        ordinal,
        lastSummaryEnd,
        `${textDropSql(session, id)}
        OR ${partDropSql(session, id, ":file", "file", numericSuffix)}
        OR EXISTS (SELECT 1 FROM tags AS t INDEXED BY idx_tags_pi_fallback_tool_owner
            WHERE t.session_id = ${session} AND t.tool_owner_message_id = ${id}
              AND t.type = 'tool' AND t.status = 'dropped')`,
    );
}

export function rangeHasHiddenMessages(
    db: Database,
    sessionId: string,
    candidates: ReadonlyMap<string, number>,
    lastSummaryEnd: number,
    start: number,
    end: number,
): boolean {
    return !!db
        .prepare(`
        WITH range(sessionId, start, end) AS (VALUES (?, ?, ?)), candidates(id, ordinal) AS (
            SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]') FROM json_each(?)
            UNION
            SELECT message_id, message_ordinal FROM range CROSS JOIN message_history_source
              INDEXED BY idx_message_history_source_session_ordinal
            WHERE session_id = range.sessionId AND message_ordinal BETWEEN range.start AND range.end
        )
        SELECT 1 FROM range CROSS JOIN candidates
        WHERE NOT (${messageVisibleInRequestSql("range.sessionId", "candidates.id", "candidates.ordinal", "?")})
        LIMIT 1
    `)
        .get(sessionId, start, end, JSON.stringify([...candidates]), lastSummaryEnd);
}
