import { resolveHarnessFromEvidence } from "@magic-context/core/features/magic-context/opencode2-relabel";
import { hasV1MessageTables, isOpenCodeV2Store } from "@magic-context/core/shared/opencode-db-path";
import type { Database as DatabaseType } from "@magic-context/core/shared/sqlite";
import { restoreRow } from "@magic-context/core/v2/fold/restore";
import { type StoreRow, V2StoreReader } from "@magic-context/core/v2/store-reader";

type DatabaseLike = Pick<DatabaseType, "prepare">;

export interface SourceSessionRow {
    id: string;
    title?: string;
    directory?: string;
    path?: string | null;
    time_created: number;
}

/** A message as OpenCode 1 stores it in its `message` table. */
export interface SourceMessageRow {
    id: string;
    time_created: number;
    data: string;
}

/** A part of a message as OpenCode 1 stores it in its `part` table. */
export interface SourcePartRow {
    id: string;
    message_id: string;
    time_created: number;
    data: string;
}

export interface SourceChat {
    session: SourceSessionRow;
    /**
     * Every message in chat order. One whose role is neither `user` nor
     * `assistant` holds nothing to copy, but a summary can begin or end with it.
     */
    messages: SourceMessageRow[];
    /** The parts of all messages. Those of one message stand in their own order. */
    parts: SourcePartRow[];
    /** How many messages of the person and the model the chat has, also those not read. */
    sourceMessageCount: number;
    /**
     * The messages from an open undo on. They are not among `messages`, except for the
     * first one when only its end was undone.
     */
    undoneMessageIds: ReadonlySet<string>;
    /** How many of the undone messages are from the person or the model. */
    undoneMessageCount: number;
}

const PART_LOOKUP_CHUNK_SIZE = 900;

/** Read the parts of these messages from OpenCode 1's table, oldest first. */
function readPartRows(db: DatabaseLike, messageIds: readonly string[]): SourcePartRow[] {
    const parts: SourcePartRow[] = [];
    // Bound each IN list below SQLite's conservative 999-variable configurations.
    for (let offset = 0; offset < messageIds.length; offset += PART_LOOKUP_CHUNK_SIZE) {
        const chunk = messageIds.slice(offset, offset + PART_LOOKUP_CHUNK_SIZE);
        parts.push(
            ...(db
                .prepare(
                    `SELECT id, message_id, time_created, data FROM part WHERE message_id IN (${chunk.map(() => "?").join(",")})`,
                )
                .all(...chunk) as SourcePartRow[]),
        );
    }
    return parts.sort((left, right) => {
        if (left.time_created !== right.time_created) {
            return left.time_created - right.time_created;
        }
        return left.id < right.id ? -1 : left.id > right.id ? 1 : 0;
    });
}

/**
 * Whether OpenCode 2 holds the current state of a chat.
 *
 * OpenCode 2 converts a store of version 1 into its own tables and leaves the old
 * ones as they were. So a chat in both is read from OpenCode 2's tables, unless
 * the person went back to OpenCode 1 and wrote there last, or the conversion has
 * not reached the chat's messages yet.
 */
export function openCode2HoldsChat(db: DatabaseLike, sessionId: string): boolean {
    if (!isOpenCodeV2Store(db)) return false;
    if (!db.prepare("SELECT 1 FROM session_v2 WHERE id = ?").get(sessionId)) return false;
    if (!hasV1MessageTables(db)) return true;

    const newest = (table: string, idColumn: string) =>
        (
            db
                .prepare(`SELECT MAX(time_updated) AS time FROM ${table} WHERE ${idColumn} = ?`)
                .get(sessionId) as { time: number | null }
        ).time;
    const oldMessages = newest("message", "session_id");
    if (oldMessages === null) return true;
    const messages = newest("session_message", "session_id");
    if (messages === null) return false;
    return (
        resolveHarnessFromEvidence(
            {
                newestV1Activity: () => oldMessages,
                newestV2Activity: () => Math.max(messages, newest("session_v2", "id") ?? 0),
            },
            sessionId,
        ) !== "opencode"
    );
}

function parseRecord(text: string): Record<string, unknown> {
    try {
        const value: unknown = JSON.parse(text);
        return value && typeof value === "object" && !Array.isArray(value)
            ? (value as Record<string, unknown>)
            : {};
    } catch {
        return {};
    }
}

/**
 * Where the person undid the chat, if they have not written since.
 *
 * Both versions of OpenCode only note the place at first. They delete the undone
 * messages when the next prompt is sent, and until then show the chat without them.
 * `partID` is set when OpenCode 1 undid only the end of a message, from that part on.
 */
function readOpenUndo(
    db: DatabaseLike,
    table: "session" | "session_v2",
    sessionId: string,
): { messageID?: unknown; partID?: unknown } {
    const columns = db.prepare(`PRAGMA table_info(${table})`).all() as Array<{ name: string }>;
    if (!columns.some((column) => column.name === "revert")) return {};
    const row = db.prepare(`SELECT revert FROM ${table} WHERE id = ?`).get(sessionId) as {
        revert: string | null;
    };
    return parseRecord(row.revert ?? "{}");
}

/** What one row becomes: the `data` of a message and of its parts in OpenCode 1's shape. */
interface ConvertedRow {
    message: Record<string, unknown>;
    parts: Array<Record<string, unknown>>;
}

/** The text of a tool result, with a mark in place of every file. */
function toolOutput(content: unknown): string {
    if (typeof content === "string") return content;
    if (!Array.isArray(content)) return "";
    return (content as Array<{ type?: string; text?: string; name?: string }>)
        .map((item) =>
            item.type === "file" ? `<file omitted: ${item.name ?? "attachment"}>` : item.text,
        )
        .filter(Boolean)
        .join("\n");
}

function convertAssistantPart(part: Record<string, unknown>): Record<string, unknown> {
    if (part.type !== "tool") return { type: part.type, text: part.text };
    const state = (part.state ?? {}) as Record<string, unknown>;
    return {
        type: "tool",
        tool: part.name,
        callID: part.id,
        state: {
            status: state.status,
            // While a call is still arriving, its input is unfinished JSON text.
            input: state.input && typeof state.input === "object" ? state.input : {},
            output: typeof state.output === "string" ? state.output : toolOutput(state.content),
            error: (state.error as { message?: unknown } | undefined)?.message,
        },
    };
}

/** `restoreRow` compares the model only for an answer, and no answer goes through it here. */
const NO_MODEL = { providerID: "", id: "" };

/** Undefined for a row that is no message, such as the mark that a run has ended. */
function convertRow(row: StoreRow): ConvertedRow | undefined {
    const data = row.data;
    switch (row.type) {
        case "assistant":
            return {
                message: {
                    role: "assistant",
                    providerID: data.model?.providerID,
                    modelID: data.model?.id,
                    tokens: data.tokens,
                },
                parts: (data.content ?? []).map(convertAssistantPart),
            };
        case "user":
            return {
                message: { role: "user" },
                parts: [
                    ...((data.skills ?? []) as Array<{ text?: string }>).map((skill) => ({
                        type: "text",
                        text: skill.text,
                    })),
                    { type: "text", text: data.text },
                    ...((data.files ?? []) as Array<{ name?: string }>).map((file) => ({
                        type: "file",
                        filename: file.name,
                    })),
                ],
            };
        case "synthetic":
        case "skill":
        case "shell":
            // The wording that OpenCode 2 itself uses for the model. A notice that is only
            // for the person gives none.
            return {
                message: { role: "user" },
                parts: restoreRow(row, NO_MODEL).flatMap((message) => message.content),
            };
        case "system":
            // OpenCode's own instructions and tools don't hold in another host.
            return { message: { role: "system" }, parts: [] };
        default:
            return undefined;
    }
}

/**
 * The id under which OpenCode 1 stored the person's message that this compaction
 * replaced, if it did.
 *
 * On OpenCode 1, Magic Context puts its compaction mark on one of the person's own
 * messages. The conversion takes that whole message for a compaction and keeps only
 * the summary under its id. The person's words are then only in the old tables.
 */
function replacedMessageId(
    db: DatabaseLike,
    reader: V2StoreReader,
    sessionId: string,
    row: StoreRow,
): string | undefined {
    let session = sessionId;
    let id = row.id;
    for (;;) {
        const old = db.prepare("SELECT data FROM message WHERE id = ?").get(id) as
            | { data: string }
            | null
            | undefined;
        if (old) return parseRecord(old.data).role === "user" ? id : undefined;
        // A fork gives each copied row a new id but keeps its place, so the id that
        // OpenCode 1 knows is on the same row of the chat it was forked from.
        const parent = reader.forkOrigin(session)?.parentSessionID;
        if (!parent) return undefined;
        const [same] = reader.page(parent, { after: row.seq - 1, through: row.seq }).rows;
        if (same?.type !== "compaction" || same.data.summary !== row.data.summary) return undefined;
        session = parent;
        id = same.id;
    }
}

function databaseFile(db: DatabaseLike): string {
    const databases = db.prepare("PRAGMA database_list").all() as Array<{
        name: string;
        file: string;
    }>;
    return databases.find((entry) => entry.name === "main")?.file ?? "";
}

/**
 * Read a chat from OpenCode 2's tables, in the shape of OpenCode 1's, so that the
 * rest of a migration needs only one way to convert it.
 */
function readOpenCode2Chat(
    db: DatabaseLike,
    sessionId: string,
    maxMessages: number | undefined,
): SourceChat {
    const session = db
        .prepare("SELECT id, title, directory, path, time_created FROM session_v2 WHERE id = ?")
        .get(sessionId) as SourceSessionRow;
    // OpenCode 2 stores a Windows folder with `/`.
    if (process.platform === "win32") {
        session.directory = session.directory?.replaceAll("/", "\\");
    }
    const messages: SourceMessageRow[] = [];
    const parts: SourcePartRow[] = [];
    const add = (row: { id: string; time_created?: number }, converted: ConvertedRow) => {
        const time = row.time_created ?? 0;
        messages.push({
            id: row.id,
            time_created: time,
            data: JSON.stringify(converted.message),
        });
        for (const [index, part] of converted.parts.entries()) {
            parts.push({
                id: `${row.id}#${index}`,
                message_id: row.id,
                time_created: time,
                data: JSON.stringify(part),
            });
        }
    };
    const oldParts = (id: string) => readPartRows(db, [id]).map((part) => parseRecord(part.data));

    const hasOldTables = hasV1MessageTables(db);
    const old = hasOldTables
        ? (db
              .prepare(
                  "SELECT id, time_created, data FROM message WHERE session_id = ? ORDER BY time_created, id",
              )
              .all(sessionId) as SourceMessageRow[])
        : [];
    const oldPositions = new Map(old.map((message, index) => [message.id, index]));

    const undo = readOpenUndo(db, "session_v2", sessionId);
    let firstUndone: number | undefined;
    const reader = new V2StoreReader(databaseFile(db));
    try {
        const rows = reader.withReadSnapshot(() => reader.history(sessionId));
        const converted = new Set(rows.map((row) => row.id));
        let nextOld = 0;
        for (const row of rows) {
            // The conversion left some old messages out. A summary can begin or end with
            // one, so it keeps its place in front of the next message that was converted.
            // Those after the last one are not added: the person undid them in OpenCode 2.
            const position = oldPositions.get(row.id) ?? -1;
            for (; nextOld <= position; nextOld++) {
                const left = old[nextOld] as SourceMessageRow;
                if (converted.has(left.id)) continue;
                const own = oldParts(left.id);
                // Marks from older plugin versions made the conversion drop the whole message.
                const isMarked =
                    parseRecord(left.data).role === "user" &&
                    own.some((part) => part.type === "compaction");
                add(left, {
                    message: { role: isMarked ? "user" : "system" },
                    parts: isMarked ? own : [],
                });
            }
            if (row.id === undo.messageID) firstUndone = messages.length;
            if (row.type !== "compaction") {
                const result = convertRow(row);
                if (result) add(row, result);
                continue;
            }
            const replaced = hasOldTables && replacedMessageId(db, reader, sessionId, row);
            if (replaced) add(row, { message: { role: "user" }, parts: oldParts(replaced) });
        }
    } finally {
        reader.close();
    }
    const isSaid = (message: SourceMessageRow) => parseRecord(message.data).role !== "system";
    const standing = messages.slice(0, firstUndone);
    const undone = messages.slice(standing.length);
    const said = standing.filter(isSaid);
    const oldest = maxMessages ? said.at(-maxMessages) : undefined;
    const kept = oldest ? standing.slice(standing.indexOf(oldest)) : standing;
    const keptIds = new Set(kept.map((message) => message.id));
    return {
        session,
        messages: kept,
        parts: parts.filter((part) => keptIds.has(part.message_id)),
        sourceMessageCount: said.length,
        undoneMessageIds: new Set(undone.map((message) => message.id)),
        undoneMessageCount: undone.filter(isSaid).length,
    };
}

function readOpenCode1Chat(
    db: DatabaseLike,
    sessionId: string,
    maxMessages: number | undefined,
): SourceChat {
    const session = db
        .prepare("SELECT id, title, directory, path, time_created FROM session WHERE id = ?")
        .get(sessionId) as SourceSessionRow | null | undefined;
    if (!session) throw new Error(`OpenCode session not found: ${sessionId}`);
    const all = db
        .prepare(
            "SELECT id, time_created, data FROM message WHERE session_id = ? ORDER BY time_created, id",
        )
        .all(sessionId) as SourceMessageRow[];
    const { messageID, partID } = readOpenUndo(db, "session", sessionId);
    const undoneAt = all.findIndex((message) => message.id === messageID);
    const firstUndone = undoneAt < 0 ? all.length : undoneAt;
    const standing = all.slice(0, partID ? firstUndone + 1 : firstUndone);
    const messages = maxMessages ? standing.slice(-maxMessages) : standing;
    const parts = readPartRows(
        db,
        messages.map((message) => message.id),
    );
    // OpenCode orders the parts of a message by id.
    const undoneFrom = parts.find((part) => part.id === partID)?.id;
    return {
        session,
        messages,
        parts:
            undoneFrom === undefined
                ? parts
                : parts.filter((part) => part.message_id !== messageID || part.id < undoneFrom),
        sourceMessageCount: standing.length,
        undoneMessageIds: new Set(all.slice(firstUndone).map((message) => message.id)),
        undoneMessageCount: all.length - firstUndone,
    };
}

/** Read a chat, or its newest `maxMessages` messages, from where OpenCode keeps it now. */
export function readSourceChat(
    db: DatabaseLike,
    sessionId: string,
    maxMessages?: number,
): SourceChat {
    if (openCode2HoldsChat(db, sessionId)) return readOpenCode2Chat(db, sessionId, maxMessages);
    if (isOpenCodeV2Store(db) && !hasV1MessageTables(db)) {
        throw new Error(`OpenCode session not found: ${sessionId}`);
    }
    return readOpenCode1Chat(db, sessionId, maxMessages);
}
