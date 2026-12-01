import { estimateTokens } from "../hooks/magic-context/read-session-formatting";
import type { CheckpointInstructionEstimate } from "../shared/rpc-types";
import type { Database } from "../shared/sqlite";

const updateRows = `SELECT data FROM session_message
    WHERE session_id = ? AND type = 'system' AND seq > ? ORDER BY seq`;

function estimateRows(rows: Iterable<unknown>): CheckpointInstructionEstimate {
    let rowsCount = 0;
    let tokens = 0;
    for (const row of rows as Iterable<{ data: string }>) {
        const { text, metadata } = JSON.parse(row.data) as {
            text?: unknown;
            metadata?: { notice?: unknown; instructionSources?: unknown };
        };
        const sources = metadata?.instructionSources;
        if (
            metadata?.notice !== "instructions" ||
            !Array.isArray(sources) ||
            sources.length === 0 ||
            !sources.every((source) => typeof source === "string" && source.length > 0) ||
            typeof text !== "string"
        )
            continue;
        rowsCount++;
        tokens += estimateTokens(text);
    }
    return { rows: rowsCount, tokens };
}

// Store estimates can include updates already replaced by newer ones in the
// prompt and omit older rows still sent until the next cached-prompt rebuild.
export function readCheckpointInstructionEstimate(
    db: Database,
    sessionID: string,
): CheckpointInstructionEstimate {
    return estimateRows(
        db
            .prepare(`SELECT data FROM session_message
            WHERE session_id = ? AND type = 'system' AND seq > COALESCE((
                SELECT seq FROM session_message WHERE session_id = ? AND type = 'compaction'
                AND json_extract(data, '$.status') = 'completed' ORDER BY seq DESC LIMIT 1
            ), -1) ORDER BY seq`)
            .iterate(sessionID, sessionID),
    );
}

type SessionEstimate = CheckpointInstructionEstimate & { id: string; title: string | null };

export function scanCheckpointInstructionEstimates(db: Database): {
    sessions: SessionEstimate[];
    skipped: number;
} {
    const threshold = 20_000;
    const sessions: SessionEstimate[] = [];
    let skipped = 0;
    // At most one token per UTF-8 byte; the stored JSON is at least as large
    // as the text it carries. Skip cheap negatives without loading or tokenizing
    // their text. Stream candidates and retain only the ten largest estimates.
    const candidates = db.prepare(`SELECT session_id AS id,
        MAX(CASE WHEN type = 'compaction' AND json_valid(data) THEN
            CASE WHEN json_extract(data, '$.status') = 'completed' THEN seq END END) AS cut,
        MAX(NOT json_valid(data)) AS unreadable
        FROM session_message WHERE type IN ('system', 'compaction') GROUP BY session_id
        HAVING unreadable OR SUM(CASE WHEN type = 'system' THEN length(CAST(data AS BLOB)) ELSE 0 END) > ?`);
    const readRows = db.prepare(updateRows);
    const getTitle = db.prepare("SELECT title FROM session_v2 WHERE id = ?");
    for (const { id, cut, unreadable } of candidates.iterate(threshold) as Iterable<{
        id: string;
        cut: number | null;
        unreadable: number;
    }>) {
        if (unreadable) {
            skipped++;
            continue;
        }
        try {
            const estimate = estimateRows(readRows.iterate(id, cut ?? -1));
            if (estimate.tokens <= threshold) continue;
            const session = getTitle.get(id) as { title: string | null } | undefined;
            sessions.push({ id, title: session?.title ?? null, ...estimate });
            sessions.sort((a, b) => b.tokens - a.tokens || a.id.localeCompare(b.id));
            if (sessions.length > 10) sessions.pop();
        } catch {
            skipped++;
        }
    }
    return { sessions, skipped };
}
