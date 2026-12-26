import { createHash } from "node:crypto";
import { readFileSync, statSync } from "node:fs";
import { hostname } from "node:os";
import { join, resolve } from "node:path";
import type { Statement } from "better-sqlite3";
import type { RawMessageOrdinalAnchor } from "../hooks/magic-context/read-session-raw";
import {
    assertOpenCodeStoreGeneration,
    openCodeDataDir,
    resolveOpenCodeDbPath,
    sourceOpenCodeDatabaseFilename,
} from "../shared/opencode-db-path";
import { sameProjectDirectory } from "../shared/project-directory-key";
import { Database } from "../shared/sqlite";
import { readCheckpointInstructionEstimate } from "./checkpoint-instruction-status";
import { IMPORTED_MC_SUMMARY } from "./imported-compaction";

/** Compatibility export; shared/opencode-db-path.ts is the single filename authority. */
export function sourceDatabaseFilename(
    channel: string,
    env: NodeJS.ProcessEnv = process.env,
): string {
    return sourceOpenCodeDatabaseFilename("v2", channel, env);
}

/** GA data root resolved by the shared host-generation-aware resolver. */
export function gaDatabasePath(
    dataHome: string,
    channel = "latest",
    env: NodeJS.ProcessEnv = process.env,
): string {
    return resolveOpenCodeDbPath("v2", { dataHome, channel, env }).path;
}

/** An absolute OPENCODE_DB moves the database, not OpenCode's media files. */
export function gaStorePaths(dataHome: string, channel: string, env = process.env) {
    return {
        database: gaDatabasePath(dataHome, channel, env),
        blobs: join(openCodeDataDir(env, dataHome), "blobs"),
    };
}

// GA core-session-message.excerpt.js and oc-audit-7a31b5c0f7.md:166-184.
export type MessageType =
    | "agent-switched"
    | "model-switched"
    | "location-switched"
    | "user"
    | "synthetic"
    | "system"
    | "skill"
    | "shell"
    | "assistant"
    | "compaction"
    | "idle";

export const RAW_MESSAGE_TYPES = [
    "user",
    "synthetic",
    "assistant",
    "skill",
    "shell",
    "system",
] as const satisfies readonly MessageType[];

const RAW_MESSAGE_TYPE_PARAMETERS = RAW_MESSAGE_TYPES.map(() => "?").join(", ");

export const V2_MESSAGE_PAGE_SQL = `WITH bounds AS (
    SELECT
        CASE WHEN ? = 0 THEN -1 ELSE COALESCE((
            SELECT seq FROM session_message
            WHERE session_id = ? AND type IN (${RAW_MESSAGE_TYPE_PARAMETERS})
            ORDER BY seq ASC LIMIT 1 OFFSET ?
        ), (SELECT MAX(seq) FROM session_message WHERE session_id = ?), -1) END AS after_seq,
        COALESCE((
            SELECT seq FROM session_message
            WHERE session_id = ? AND type IN (${RAW_MESSAGE_TYPE_PARAMETERS})
            ORDER BY seq ASC LIMIT 1 OFFSET ?
        ), ?) AS watermark_seq
)
SELECT id, session_id, type, seq, time_created, data FROM session_message, bounds
WHERE session_id = ?
  AND type IN (${RAW_MESSAGE_TYPE_PARAMETERS})
  AND seq > bounds.after_seq
  AND seq <= bounds.watermark_seq
ORDER BY seq ASC LIMIT ?`;
export interface MessageData {
    [key: string]: unknown;
    content?: Array<Record<string, unknown>>;
    text?: string;
    finish?: string;
    outcome?: "succeeded" | "failed" | "interrupted";
    error?: unknown;
    model?: { id: string; providerID: string; variant?: string };
    tokens?: {
        input: number;
        output: number;
        reasoning: number;
        cache: { read: number; write: number };
    };
    time?: { created: number; completed?: number; streamed?: number };
}
export interface IdleData extends MessageData {
    outcome: "succeeded" | "failed" | "interrupted";
}
export interface CompactionData extends MessageData {
    status: string;
    summary?: string;
    recent?: string;
}
export interface StoreRow<T extends MessageType = MessageType> {
    id: string;
    session_id: string;
    type: T;
    seq: number;
    time_created?: number;
    data: T extends "idle" ? IdleData : T extends "compaction" ? CompactionData : MessageData;
}
export type MediaBlob = string | { data: string; savedPath: string };
interface RawRow extends Omit<StoreRow, "data"> {
    data: string;
}

export const V2_STORE_READER_DEBUG_COUNTER_KEY = "magic-context.v2.store-reader-debug";

export interface V2StoreReaderDebugOperation {
    calls: number;
    decodedRows: number;
    maxDecodedRows: number;
}

export interface V2StoreReaderDebugQuery {
    operation: string;
    statement: string;
    rows: number;
    elapsedMs: number;
}

export interface V2StoreReaderDebugCounters {
    decodedRows: number;
    operations: Record<string, V2StoreReaderDebugOperation>;
    openReaders: number;
    maxOpenReaders: number;
    readersOpened: number;
    readersClosed: number;
    queries?: V2StoreReaderDebugQuery[];
    captureQueries?: boolean;
}

export interface V2MessageOrdinalAnchor {
    timeCreated: number;
    id: string;
}

export interface V2MessageOrdinalEntry extends V2MessageOrdinalAnchor {
    contributesOrdinal: boolean;
    hasValidInfo: boolean;
}

/** Where an OpenCode 2 fork was cut from its parent (`session_v2.fork_boundary`). */
export interface V2RevertSuffix {
    predecessor: { id: string; seq: number };
    messageIDs: string[];
}

export interface V2ForkOrigin {
    parentSessionID: string;
    /** `before`: rows strictly before the message were copied; `through`: up to and including it. */
    boundary: { type: "before" | "through"; messageID: string };
}

/** The identity columns of one `session_message` row. */
export interface V2RowStamp {
    id: string;
    type: MessageType;
    seq: number;
    time_created: number;
}

const debugSymbol = Symbol.for(V2_STORE_READER_DEBUG_COUNTER_KEY);
const debugGlobal = globalThis as typeof globalThis & {
    [key: symbol]: V2StoreReaderDebugCounters | undefined;
};

const QUERY_STATEMENTS: Readonly<Record<string, string>> = {
    messagePage: V2_MESSAGE_PAGE_SQL,
    messageCount:
        "SELECT COUNT(*) AS count FROM session_message WHERE session_id = ? AND type IN (?)",
    storedMessageCount: "SELECT COUNT(*) AS count FROM session_message WHERE session_id = ?",
    messageById:
        "SELECT id, session_id, type, seq, time_created, data FROM session_message WHERE session_id = ? AND id = ? AND type IN (?) LIMIT 1",
    messageExistsById:
        "SELECT 1 FROM session_message WHERE id = ? AND session_id = ? AND type IN (?) LIMIT 1",
    messageOrdinalById:
        "SELECT seq FROM session_message WHERE session_id = ? AND id = ? AND type IN (?) LIMIT 1",
    messageIdOrdinals:
        "SELECT id FROM session_message WHERE session_id = ? AND seq >= ? AND type IN (?) ORDER BY seq ASC LIMIT ?",
    messageOrdinalPage:
        "SELECT id, type, seq, json_valid(data) AS valid FROM session_message WHERE session_id = ? AND seq > ? ORDER BY seq ASC, id ASC LIMIT ?",
    rawRowsThrough:
        "SELECT id, session_id, type, seq, time_created, data FROM session_message WHERE session_id = ? AND type IN (?) AND seq <= ? ORDER BY seq DESC LIMIT ?",
};

function debugCounters(): V2StoreReaderDebugCounters {
    const counters = (debugGlobal[debugSymbol] ??= {
        decodedRows: 0,
        operations: {},
        openReaders: 0,
        maxOpenReaders: 0,
        readersOpened: 0,
        readersClosed: 0,
    });
    counters.openReaders ??= 0;
    counters.maxOpenReaders ??= 0;
    counters.readersOpened ??= 0;
    counters.readersClosed ??= 0;
    return counters;
}

function returnedRowCount(value: unknown): number {
    if (Array.isArray(value)) return value.length;
    if (value === null || value === undefined || value === false) return 0;
    return 1;
}

function trackDecodeOperation<T>(name: string, operation: () => T): T {
    const counters = debugCounters();
    const before = counters.decodedRows;
    const started = performance.now();
    let value: T | undefined;
    try {
        value = operation();
        return value;
    } finally {
        const decodedRows = counters.decodedRows - before;
        const current = counters.operations[name] ?? {
            calls: 0,
            decodedRows: 0,
            maxDecodedRows: 0,
        };
        current.calls += 1;
        current.decodedRows += decodedRows;
        current.maxDecodedRows = Math.max(current.maxDecodedRows, decodedRows);
        counters.operations[name] = current;
        const statement = QUERY_STATEMENTS[name];
        if (counters.captureQueries && statement) {
            (counters.queries ??= []).push({
                operation: name,
                statement,
                rows: returnedRowCount(value),
                elapsedMs: performance.now() - started,
            });
        }
    }
}

export function getV2StoreReaderDebugCounters(): V2StoreReaderDebugCounters {
    const counters = debugCounters();
    return {
        decodedRows: counters.decodedRows,
        operations: Object.fromEntries(
            Object.entries(counters.operations).map(([name, operation]) => [
                name,
                { ...operation },
            ]),
        ),
        openReaders: counters.openReaders,
        maxOpenReaders: counters.maxOpenReaders,
        readersOpened: counters.readersOpened,
        readersClosed: counters.readersClosed,
        ...(counters.captureQueries
            ? {
                  captureQueries: true,
                  queries: counters.queries?.map((query) => ({ ...query })) ?? [],
              }
            : {}),
    };
}

export function resetV2StoreReaderDebugCounters(options: { captureQueries?: boolean } = {}): void {
    debugGlobal[debugSymbol] = {
        decodedRows: 0,
        operations: {},
        openReaders: 0,
        maxOpenReaders: 0,
        readersOpened: 0,
        readersClosed: 0,
        ...(options.captureQueries ? { captureQueries: true, queries: [] } : {}),
    };
}

function decode(row: RawRow): StoreRow {
    debugCounters().decodedRows += 1;
    const data: unknown = JSON.parse(row.data);
    if (!data || typeof data !== "object" || Array.isArray(data)) {
        throw new Error(`Invalid session_message data at seq ${row.seq}`);
    }
    if (
        row.type === "idle" &&
        !["succeeded", "failed", "interrupted"].includes(String((data as IdleData).outcome))
    ) {
        throw new Error(`Invalid idle outcome at seq ${row.seq}`);
    }
    return { ...row, data: data as MessageData };
}

interface ReaderConnection {
    db: Database;
    statements: Map<string, Statement>;
    identity: string;
    leases: number;
    retired: boolean;
    ordinalVersion?: number;
    ordinalSequences: Map<string, number[]>;
    /** Whether this database has OpenCode's `session_part` table (2.2.2 and later). */
    partTable?: boolean;
    /** Whether this database has OpenCode's media `blob` table (2.3 and later). */
    blobTable?: boolean;
    /** Whether this database has OpenCode's disk-backed blob metadata (2.6 and later). */
    diskBlobTable?: boolean;
}

function fileIdentity(path: string): string {
    const stat = statSync(path);
    // A remount can change the device number without replacing the file.
    return `${stat.ino}:${stat.birthtimeMs}`;
}

function openConfirmed(path: string, identity: string): Database | undefined {
    const db = new Database(path, { readonly: true, fileMustExist: true });
    try {
        // The SQLite bindings don't expose descriptor identity. Path stats detect
        // a rename during open, but not a swap away and back or an in-place
        // overwrite that keeps the inode (copying a backup over the file). They
        // also can't tell whether OpenCode, after a backup was moved over its
        // path while it runs, still serves drafts from its own connection to
        // the old, unlinked file.
        // `hostIdentity()` also includes the machine's host name, read on every
        // call: a host name that changes while the process runs changes every
        // identity. That costs a cache rebuild (or one refused turn if it lands
        // inside a pass's restore), never a wrong request.
        if (fileIdentity(path) === identity) {
            assertOpenCodeStoreGeneration(db, "v2", path);
            return db;
        }
    } catch (error) {
        db.close();
        throw error;
    }
    db.close();
    return undefined;
}

function connect(path: string, identity = fileIdentity(path)): ReaderConnection {
    let db = openConfirmed(path, identity);
    if (!db) {
        identity = fileIdentity(path);
        db = openConfirmed(path, identity);
        if (!db) throw new Error("OpenCode database file changed during reader open");
    }
    const counters = debugCounters();
    counters.openReaders += 1;
    counters.readersOpened += 1;
    counters.maxOpenReaders = Math.max(counters.maxOpenReaders, counters.openReaders);
    return {
        db,
        statements: new Map(),
        identity,
        leases: 0,
        retired: false,
        ordinalSequences: new Map(),
    };
}

function closeConnection(connection: ReaderConnection): void {
    connection.statements.clear();
    try {
        connection.db.close();
    } finally {
        const counters = debugCounters();
        counters.openReaders = Math.max(0, counters.openReaders - 1);
        counters.readersClosed += 1;
    }
}

/** Boot-scoped read-only handles. Each lease still closes in the caller's finally block.
 * Statements and revision-checked ordinal anchors are cached; WAL commits invalidate anchors.
 * A replaced/missing file cannot reuse the old inode, and disposal releases all handles.
 *
 * Work that opens readers over a long time (a hidden run polls the store for its whole
 * lifetime) takes a `hold()`. Closing the pool while a hold is outstanding only marks it
 * closing: readers can still be opened until the last hold is released, and leased
 * readers stay open until released. Without the hold, disposing mid-run made the next poll
 * fail with "Store reader pool is closed". */
export class V2StoreReaderPool {
    private readonly connections = new Map<string, ReaderConnection>();
    private closed = false;
    private closing = false;
    private holds = 0;
    private leases = 0;
    private readonly idleWaiters = new Set<() => void>();

    constructor(private readonly capacity = 4) {
        if (!Number.isSafeInteger(capacity) || capacity < 1)
            throw new Error("Invalid reader capacity");
    }

    open(path: string, blobsRoot?: string): V2StoreReader {
        return new V2StoreReader(path, this, blobsRoot);
    }

    acquire(path: string): ReaderConnection {
        if (this.closing && this.holds === 0) throw new Error("Store reader pool is closed");
        const key = resolve(path);
        const identity = fileIdentity(key);
        let connection = this.connections.get(key);
        if (connection && connection.identity !== identity) {
            this.connections.delete(key);
            this.retire(connection);
            connection = undefined;
        }
        if (!connection) connection = connect(key, identity);
        connection.leases++;
        this.leases++;
        this.connections.delete(key);
        this.connections.set(key, connection);
        while (this.connections.size > this.capacity) {
            const oldest = this.connections.entries().next().value;
            if (!oldest) break;
            this.connections.delete(oldest[0]);
            this.retire(oldest[1]);
        }
        return connection;
    }

    release(connection: ReaderConnection): void {
        connection.leases--;
        this.leases--;
        if (connection.retired && connection.leases === 0) closeConnection(connection);
        if (this.closing && this.holds === 0 && this.leases === 0) this.finishClose();
    }

    private retire(connection: ReaderConnection): void {
        connection.retired = true;
        if (connection.leases === 0) closeConnection(connection);
    }

    /**
     * Keep the pool serving new leases until the returned release is called. New
     * holds are refused once the pool starts closing.
     */
    hold(): () => void {
        if (this.closed || this.closing) throw new Error("Store reader pool is closed");
        this.holds++;
        let released = false;
        return () => {
            if (released) return;
            released = true;
            this.holds--;
            if (this.holds === 0 && this.closing) this.retireConnections();
        };
    }

    /** True once every handle is closed and no further reader can be opened. */
    isClosed(): boolean {
        return this.closed;
    }

    /** Number of outstanding holds. */
    holdCount(): number {
        return this.holds;
    }

    /** Retire connections once no holds remain, then close after all leases are released. */
    close(): void {
        if (this.closed || this.closing) return;
        this.closing = true;
        if (this.holds === 0) this.retireConnections();
    }

    /**
     * `close()`, then wait at most `timeoutMs` for the pool to actually close. Resolves
     * true when it closed within the wait. On false the pool is still closing and will
     * close after outstanding holds and leases are released.
     */
    async closeWhenIdle(timeoutMs: number): Promise<boolean> {
        this.close();
        if (this.closed) return true;
        let timer: ReturnType<typeof setTimeout> | undefined;
        let waiter: (() => void) | undefined;
        try {
            await new Promise<void>((resolve) => {
                waiter = resolve;
                this.idleWaiters.add(resolve);
                timer = setTimeout(resolve, Math.max(0, timeoutMs));
            });
        } finally {
            if (timer) clearTimeout(timer);
            if (waiter) this.idleWaiters.delete(waiter);
        }
        return this.closed;
    }

    private retireConnections(): void {
        for (const connection of this.connections.values()) this.retire(connection);
        this.connections.clear();
        if (this.leases === 0) this.finishClose();
    }

    private finishClose(): void {
        this.closed = true;
        for (const resolve of this.idleWaiters) resolve();
        this.idleWaiters.clear();
    }
}

/**
 * The stored-times read for `count` message ids of one session. The ids are
 * looked up through the primary key; `+session_id` keeps SQLite from choosing
 * the host's (session_id, time_created, id) index instead, which walks every
 * row of the session for each batch of ids. The session is still checked on
 * each row found.
 */
export function messageTimesQuery(count: number, withVersions = false): string {
    return `SELECT id, COALESCE(time_created, json_extract(data, '$.time.created')) AS created,
                   json_extract(data, '$.time.completed') AS completed
                   ${withVersions ? ", type, seq, time_created AS version_created, time_updated AS version_updated" : ""}
            FROM session_message WHERE +session_id = ? AND id IN (${Array.from({ length: count }, () => "?").join(",")})`;
}

export interface V2MessageTimeVersion {
    id: string;
    type: string;
    seq: number;
    created: number | null;
    updated: number | null;
}

export const RETROSPECTIVE_SESSION_PAGE_SIZE = 500;

/** How many rows each of the two reads in `USER_ACTIVITY_TIME_SQL` may look at per session. */
export const USER_ACTIVITY_ROW_LIMIT = 16;

/**
 * When the user last wrote in the session of the surrounding `session_v2` row,
 * reading at most two times `USER_ACTIVITY_ROW_LIMIT` message rows.
 *
 * No host index holds both type and time. Walking the time index back to the
 * newest user row therefore looks up every assistant row since then in the
 * table, tens of thousands in a session that works alone for a long time. So
 * the walk by time stops after a few rows. When it meets a user row, that row is
 * the newest one by time. Otherwise the answer is the latest time among the
 * newest user rows by sequence, which the index on session, type and sequence
 * finds directly.
 *
 * Sequence is the order in which the host stored the rows, and forks and
 * converted OpenCode 1 sessions keep it equal to the order of time. The two
 * differ after the system clock was set back, and in an imported session whose
 * file lists its messages in another order. The answer is then too old only if
 * the newest user row by time has at least 16 newer rows of other types and at
 * least 16 user rows stored after it.
 */
export const USER_ACTIVITY_TIME_SQL = `COALESCE((
                    SELECT time_created FROM (
                        SELECT type, time_created FROM session_message
                        WHERE session_id = session_v2.id
                        ORDER BY time_created DESC LIMIT ${USER_ACTIVITY_ROW_LIMIT}
                    ) WHERE type = 'user' ORDER BY time_created DESC LIMIT 1
                ), (
                    SELECT MAX(time_created) FROM (
                        SELECT time_created FROM session_message
                        WHERE session_id = session_v2.id AND type = 'user'
                        ORDER BY seq DESC LIMIT ${USER_ACTIVITY_ROW_LIMIT}
                    )
                ))`;

/** Opens an existing store read-only; missing/corrupt stores propagate errors, never an empty history. */
export class V2StoreReader {
    private readonly db: Database;
    private readonly connection: ReaderConnection;
    private closed = false;
    constructor(
        private readonly path: string,
        private readonly pool?: V2StoreReaderPool,
        private readonly blobsRoot?: string,
    ) {
        this.connection = pool ? pool.acquire(path) : connect(path);
        this.db = this.connection.db;
    }

    /** Identifies the database file as checked at connection open: the
     * machine's host name, the resolved path, and the file's inode and
     * creation time recorded when the connection was opened.
     * If OpenCode's database file is later replaced (for example a new file moved
     * over the same path), a connection opened earlier keeps reading the old file.
     * Recording identity at open time, rather than checking the path again, stops
     * that old connection from reporting the new file's identity, so the fold cache
     * cannot pair rows read from one file with history cached for the other. */
    hostIdentity(): string {
        return createHash("sha256")
            .update(JSON.stringify([hostname(), resolve(this.path), this.connection.identity]))
            .digest("hex");
    }

    /** Check the byte limit in the same read snapshot as hydration. */
    reconciliationRow(
        sessionId: string,
        after: number,
        afterId: string | undefined,
        maxBytes: number,
    ): { row: StoreRow; digest: string; bytes: number } | null | "oversized" | "missing-anchor" {
        this.db.exec("BEGIN");
        try {
            return this.readReconciliationRow(sessionId, after, afterId, maxBytes);
        } finally {
            this.db.exec("ROLLBACK");
        }
    }

    matchesReconciliationPage(
        sessionId: string,
        start: number,
        anchor: string | undefined,
        maxBytes: number,
        fingerprints: readonly string[],
        short: boolean,
        current: () => boolean,
    ): boolean {
        if (fileIdentity(this.path) !== this.connection.identity) return false;
        this.db.exec("BEGIN");
        try {
            let ordinal = start;
            let remaining = maxBytes;
            for (const expected of fingerprints) {
                if (!current()) return false;
                const row = this.readReconciliationRow(
                    sessionId,
                    ordinal++,
                    anchor,
                    remaining,
                    false,
                );
                if (!row || typeof row === "string" || row.digest !== expected) return false;
                remaining -= row.bytes;
                anchor = row.id;
            }
            return (
                !short || this.readReconciliationRow(sessionId, ordinal, anchor, -1, false) === null
            );
        } finally {
            this.db.exec("ROLLBACK");
        }
    }

    private readReconciliationRow(
        sessionId: string,
        after: number,
        afterId: string | undefined,
        maxBytes: number,
        hydrate?: true,
    ):
        | { id: string; row: StoreRow; digest: string; bytes: number }
        | null
        | "oversized"
        | "missing-anchor";
    private readReconciliationRow(
        sessionId: string,
        after: number,
        afterId: string | undefined,
        maxBytes: number,
        hydrate: false,
    ): { id: string; digest: string; bytes: number } | null | "oversized" | "missing-anchor";
    private readReconciliationRow(
        sessionId: string,
        after: number,
        afterId: string | undefined,
        maxBytes: number,
        hydrate = true,
    ):
        | { id: string; row?: StoreRow; digest: string; bytes: number }
        | null
        | "oversized"
        | "missing-anchor" {
        const seq = afterId ? this.sequenceForId(sessionId, afterId) : undefined;
        if (afterId !== undefined && seq === undefined) return "missing-anchor";
        const row = this.prepare(`SELECT id, type, length(CAST(data AS BLOB)) AS bytes
                FROM session_message WHERE session_id = ? AND type IN (${RAW_MESSAGE_TYPE_PARAMETERS})
                AND seq > ? ORDER BY seq LIMIT 1 OFFSET ?`).get(
            sessionId,
            ...RAW_MESSAGE_TYPES,
            seq ?? -1,
            seq === undefined ? after : 0,
        ) as { id: string; type: string; bytes: number } | null;
        if (!row) return null;
        if (maxBytes < 0) return "oversized";
        const parts =
            row.type === "assistant" && this.hasPartTable()
                ? (
                      this.prepare(
                          "SELECT coalesce(sum(length(CAST(data AS BLOB))),0) AS bytes FROM session_part WHERE message_id = ?",
                      ).get(row.id) as { bytes: number }
                  ).bytes
                : 0;
        const bytes = row.bytes + parts;
        if (bytes > maxBytes) return "oversized";
        const raw = this.prepare(
            `SELECT id, session_id, type, seq, time_created, data FROM session_message
                 WHERE session_id = ? AND id = ?`,
        ).get(sessionId, row.id) as RawRow;
        const hash = createHash("sha256");
        hash.update(JSON.stringify([raw.id, raw.session_id, raw.type, raw.seq, raw.time_created]));
        // Lengths separate the message text and each ordered part without copying the JSON.
        const append = (data: string) => hash.update(`${Buffer.byteLength(data)}:`).update(data);
        append(raw.data);
        if (!hydrate) {
            if (raw.type === "assistant" && parts > 0) {
                const rows = this.prepare(
                    "SELECT data FROM session_part WHERE message_id = ? ORDER BY ordinal ASC",
                ).all(raw.id) as Array<{ data: string }>;
                for (const part of rows) append(part.data);
            }
            return { id: raw.id, digest: hash.digest("hex"), bytes };
        }
        const message = this.withParts([decode(raw)], append)[0]!;
        return { id: raw.id, row: message, digest: hash.digest("hex"), bytes };
    }

    private prepare(sql: string): Statement {
        if (this.closed) throw new Error("Store reader is closed");
        const statements = this.connection.statements;
        let statement = statements.get(sql);
        if (!statement) {
            statement = this.db.prepare(sql);
            // Dynamic IN clauses can have many lengths. Bound their retained statements.
            if (statements.size >= 128) statements.clear();
            statements.set(sql, statement);
        }
        return statement;
    }

    withReadSnapshot<T>(read: () => T): T {
        return this.db.transaction(read).deferred();
    }

    /** Whether this database has OpenCode's `session_part` table. Checked once per
     * connection: the host creates it in a schema migration before plugins load. */
    private hasPartTable(): boolean {
        this.connection.partTable ??= Boolean(
            this.prepare(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'session_part'",
            ).get(),
        );
        return this.connection.partTable;
    }

    /**
     * Give assistant rows the content OpenCode itself reads. With
     * `experimental.part_rows` (OpenCode 2.2.6) an assistant message's content is
     * stored in `session_part`, one row per part, and its `session_message` row
     * keeps `content: []`. OpenCode reads a row with part rows as those parts, in
     * ordinal order, followed by any inline content, or the parts alone when the
     * row has no content array (`withParts` in `@opencode/core` 2.2.6), so this
     * reader composes it the same way. A row without part rows is returned
     * unchanged, so sessions that never used part rows read exactly the bytes
     * they did before.
     */
    private withParts(rows: StoreRow[], observeText?: (text: string) => void): StoreRow[] {
        const ids = rows.flatMap((row) => (row.type === "assistant" ? [row.id] : []));
        if (ids.length === 0 || !this.hasPartTable()) return rows;
        const parts = new Map<string, unknown[]>();
        for (let offset = 0; offset < ids.length; offset += 500) {
            const chunk = ids.slice(offset, offset + 500);
            const partRows = this.prepare(
                `SELECT message_id, ordinal, data FROM session_part
                     WHERE message_id IN (${chunk.map(() => "?").join(", ")})
                     ORDER BY message_id ASC, ordinal ASC`,
            ).all(...chunk) as Array<{ message_id: string; ordinal: number; data: string }>;
            for (const part of partRows) {
                observeText?.(part.data);
                let data: unknown;
                try {
                    data = JSON.parse(part.data);
                } catch {
                    throw new Error(
                        `Invalid session_part data for ${part.message_id} at ordinal ${part.ordinal}`,
                    );
                }
                const list = parts.get(part.message_id);
                if (list) list.push(data);
                else parts.set(part.message_id, [data]);
            }
        }
        if (parts.size === 0) return rows;
        return rows.map((row) => {
            const content = parts.get(row.id);
            if (!content) return row;
            const inline = (row.data as { content?: unknown }).content;
            return {
                ...row,
                data: {
                    ...row.data,
                    content: (Array.isArray(inline)
                        ? [...content, ...inline]
                        : content) as MessageData["content"],
                },
            };
        });
    }
    /**
     * The base64 payload behind a stored `media:<sha256>` reference. OpenCode 2.6
     * keeps the bytes on disk and also names the saved file in the request; older
     * attachments may still be in the legacy table and have no saved path.
     *
     * Returns null when the payload is absent, and undefined when the database has
     * neither blob table. Corruption and read failures propagate instead of being
     * mistaken for a missing attachment.
     */
    mediaBlob(hash: string, sessionID: string): MediaBlob | null | undefined {
        if (!/^[0-9a-f]{64}$/.test(hash)) throw new Error("Invalid media blob hash");
        // OpenCode 2.5 already uses blob_v2 for other assets, but has no session refs.
        this.connection.diskBlobTable ??= Boolean(
            this.prepare(
                `SELECT 1 WHERE (SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name IN ('blob_v2', 'blob_ref_v2')) = 2`,
            ).get(),
        );
        if (
            this.connection.diskBlobTable &&
            this.prepare(
                `SELECT 1 FROM blob_v2 AS b JOIN blob_ref_v2 AS r ON r.blob_id = b.id
                 WHERE b.session_id = ? AND r.session_id = b.session_id AND b.hash = ? LIMIT 1`,
            ).get(sessionID, hash)
        ) {
            if (!this.blobsRoot) throw new Error("OpenCode media blob directory is not configured");
            const savedPath = join(this.blobsRoot, hash);
            let bytes: Buffer | undefined;
            try {
                bytes = readFileSync(savedPath);
            } catch (error) {
                if (!(error instanceof Error && "code" in error && error.code === "ENOENT"))
                    throw error;
            }
            if (bytes !== undefined) {
                if (createHash("sha256").update(bytes).digest("hex") !== hash)
                    throw new Error(`OpenCode media blob ${hash} failed SHA-256 verification`);
                return { data: bytes.toString("base64"), savedPath };
            }
        }
        this.connection.blobTable ??= Boolean(
            this.prepare(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'blob'",
            ).get(),
        );
        if (!this.connection.blobTable) return this.connection.diskBlobTable ? null : undefined;
        const row = this.prepare("SELECT data FROM blob WHERE hash = ?").get(hash) as
            | { data: unknown }
            | null
            | undefined;
        if (!row) return null;
        if (!(row.data instanceof Uint8Array))
            throw new Error(`media blob ${hash} is not stored as bytes`);
        return Buffer.from(row.data.buffer, row.data.byteOffset, row.data.byteLength).toString(
            "base64",
        );
    }

    close(): void {
        if (this.closed) return;
        this.closed = true;
        if (this.pool) this.pool.release(this.connection);
        else closeConnection(this.connection);
    }

    /** Exclusive cursor, ascending seq. IDs are not chronological in the v2 store. */
    page(
        sessionID: string,
        options: {
            after?: number;
            through?: number;
            limit?: number;
            type?: MessageType;
            preferTypeIndex?: boolean;
        } = {},
    ): { rows: StoreRow[]; cursor: number | undefined } {
        return trackDecodeOperation("page", () => {
            const limit = options.limit ?? 100;
            if (!Number.isSafeInteger(limit) || limit < 1 || limit > 10000)
                throw new Error("Invalid page limit");
            const after = options.after ?? -1;
            if (!Number.isSafeInteger(after)) throw new Error("Invalid seq cursor");
            if (options.through !== undefined && !Number.isSafeInteger(options.through))
                throw new Error("Invalid seq upper bound");
            // The host store has no planner statistics. For a rare type, keep
            // seq out of index selection so SQLite reads just that type in seq order.
            const seq = options.type && options.preferTypeIndex ? "+seq" : "seq";
            const predicates = ["session_id = ?", `${seq} > ?`];
            const parameters: Array<string | number> = [sessionID, after];
            if (options.through !== undefined) {
                predicates.push(`${seq} <= ?`);
                parameters.push(options.through);
            }
            if (options.type) {
                predicates.push("type = ?");
                parameters.push(options.type);
            }
            const rows = this.withParts(
                (
                    this.prepare(`SELECT id, session_id, type, seq, time_created, data FROM session_message
                        WHERE ${predicates.join(" AND ")}
                        ORDER BY seq ASC LIMIT ?`).all(...parameters, limit) as RawRow[]
                ).map(decode),
            );
            return { rows, cursor: rows.at(-1)?.seq };
        });
    }

    /**
     * Read one page from the contiguous raw-message ordinal space. OpenCode seq
     * includes non-conversation rows, so the CTE maps the two ordinal boundaries
     * to seq values without hydrating any row outside the requested page.
     */
    messagePage(
        sessionID: string,
        afterOrdinal: number,
        limit: number,
        finalWatermark: number,
        after?: RawMessageOrdinalAnchor,
    ): StoreRow[] {
        return trackDecodeOperation("messagePage", () => {
            if (!Number.isSafeInteger(afterOrdinal) || afterOrdinal < 0)
                throw new Error("Invalid raw-message ordinal cursor");
            if (!Number.isSafeInteger(limit) || limit < 1 || limit > 10000)
                throw new Error("Invalid page limit");
            if (!Number.isSafeInteger(finalWatermark) || finalWatermark < 0)
                throw new Error("Invalid raw-message watermark");
            const pageSize = Math.min(limit, finalWatermark - afterOrdinal);
            if (pageSize <= 0) return [];
            // A carried row id maps to seq with a point lookup, not another
            // ordinal OFFSET. The remaining ordinal count bounds the watermark.
            if (after) {
                const anchor = this.prepare(
                    "SELECT seq FROM session_message WHERE session_id = ? AND id = ?",
                ).get(sessionID, after.id) as { seq: number } | undefined;
                if (anchor) {
                    return this.withParts(
                        (
                            this.prepare(`SELECT id, session_id, type, seq, time_created, data
                        FROM session_message WHERE session_id = ? AND seq > ?
                        AND type IN (${RAW_MESSAGE_TYPE_PARAMETERS}) ORDER BY seq ASC LIMIT ?`).all(
                                sessionID,
                                anchor.seq,
                                ...RAW_MESSAGE_TYPES,
                                pageSize,
                            ) as RawRow[]
                        ).map(decode),
                    );
                }
            }
            const maximumSeq = Number.MAX_SAFE_INTEGER;
            // A cursor past the last ordinal must stay after the session's rows;
            // falling back to -1 would replay the first message under that ordinal.
            const rows = this.prepare(V2_MESSAGE_PAGE_SQL).all(
                afterOrdinal,
                sessionID,
                ...RAW_MESSAGE_TYPES,
                Math.max(0, afterOrdinal - 1),
                sessionID,
                sessionID,
                ...RAW_MESSAGE_TYPES,
                finalWatermark - 1,
                maximumSeq,
                sessionID,
                ...RAW_MESSAGE_TYPES,
                pageSize,
            ) as RawRow[];
            return this.withParts(rows.map(decode));
        });
    }

    messageCount(sessionID: string): number {
        return trackDecodeOperation("messageCount", () => {
            const rawTypes = RAW_MESSAGE_TYPES.map(() => "?").join(", ");
            const row = this.prepare(
                `SELECT COUNT(*) AS count FROM session_message
                     WHERE session_id = ? AND type IN (${rawTypes})`,
            ).get(sessionID, ...RAW_MESSAGE_TYPES) as { count?: number } | undefined;
            return typeof row?.count === "number" ? row.count : 0;
        });
    }

    /** Read numbered rows and converted marker ids in the same range query. The next
     * numbered row is an exclusive bound, so a marker immediately after the range
     * is visible without taking that next row's ordinal. */
    expandMessageRange(
        sessionID: string,
        from: number,
        through: number,
    ): { rows: StoreRow[]; imported: Array<{ id: string; seq: number }> } {
        if (
            !Number.isSafeInteger(from) ||
            from < 1 ||
            !Number.isSafeInteger(through) ||
            through < from
        ) {
            throw new Error("Invalid raw-message range");
        }
        const found = this.prepare(`WITH bounds AS (
            SELECT (SELECT seq FROM session_message
                    WHERE session_id = ? AND type IN (${RAW_MESSAGE_TYPE_PARAMETERS})
                    ORDER BY seq LIMIT 1 OFFSET ?) AS first,
                   (SELECT seq FROM session_message
                    WHERE session_id = ? AND type IN (${RAW_MESSAGE_TYPE_PARAMETERS})
                    ORDER BY seq LIMIT 1 OFFSET ?) AS next
        )
        SELECT id, session_id, type, seq, time_created,
               CASE WHEN type != 'compaction' THEN data END AS data
        FROM bounds CROSS JOIN session_message
        WHERE session_id = ? AND seq >= bounds.first AND seq < coalesce(bounds.next, ?)
          AND (type IN (${RAW_MESSAGE_TYPE_PARAMETERS}) OR (type = 'compaction'
               AND CASE WHEN json_valid(data) THEN json_extract(data, '$.summary') END = ?))
        ORDER BY seq`).iterate(
            sessionID,
            ...RAW_MESSAGE_TYPES,
            from - 1,
            sessionID,
            ...RAW_MESSAGE_TYPES,
            through,
            sessionID,
            Number.MAX_SAFE_INTEGER,
            ...RAW_MESSAGE_TYPES,
            IMPORTED_MC_SUMMARY,
        ) as Iterable<RawRow>;
        const rows: StoreRow[] = [];
        const imported: Array<{ id: string; seq: number }> = [];
        for (const row of found) {
            if (row.type === "compaction") imported.push({ id: row.id, seq: row.seq });
            else rows.push(decode(row));
        }
        return { rows: this.withParts(rows), imported };
    }

    /** Look up old user parts as one batch, only when the range has imported markers. */
    expandImportedUserParts(sessionID: string, ids: readonly string[]): Map<string, unknown[]> {
        const parts = new Map<string, unknown[]>();
        if (ids.length === 0) return parts;
        let statement: Statement;
        try {
            statement = this.prepare(`SELECT m.id, p.data FROM json_each(?) AS marker
                CROSS JOIN message AS m ON m.id = marker.value AND m.session_id = ?
                CROSS JOIN part AS p ON p.message_id = m.id AND +p.session_id = m.session_id
                WHERE CASE WHEN json_valid(m.data) THEN json_extract(m.data, '$.role') END = 'user'
                  AND CASE WHEN json_valid(p.data) THEN json_extract(p.data, '$.type') END <> 'compaction'
                ORDER BY m.id, p.time_created, p.id`);
        } catch (error) {
            // Some stores no longer have the legacy tables. Missing tables don't
            // turn an otherwise readable range into an error.
            if (error instanceof Error && /\bno such table: (?:message|part)$/.test(error.message))
                return parts;
            throw error;
        }
        for (const row of statement.iterate(JSON.stringify(ids), sessionID) as Iterable<{
            id: string;
            data: string;
        }>) {
            const part: unknown = JSON.parse(row.data);
            const found = parts.get(row.id);
            if (found) found.push(part);
            else parts.set(row.id, [part]);
        }
        return parts;
    }

    /** Count only appended conversational rows, using the host's session/sequence index. */
    messageCountAfterSequence(sessionID: string, after: number, through: number): number {
        const rawTypes = RAW_MESSAGE_TYPES.map(() => "?").join(", ");
        const row = this.prepare(
            `SELECT COUNT(*) AS count FROM session_message
             WHERE session_id = ? AND seq > ? AND seq <= ? AND type IN (${rawTypes})`,
        ).get(sessionID, after, through, ...RAW_MESSAGE_TYPES) as { count?: number } | undefined;
        return typeof row?.count === "number" ? row.count : 0;
    }

    /**
     * One page of host sessions with the directory each was created in, in
     * ascending id order after `afterSessionID` (exclusive; null starts at the
     * beginning). Feeds the session-to-project backfill.
     */
    sessionDirectoryPage(
        afterSessionID: string | null,
        limit: number,
    ): Array<{ sessionId: string; directory: string }> {
        const rows = this.prepare(
            `SELECT id, COALESCE(directory, '') AS directory FROM session_v2
                 WHERE id > ? ORDER BY id ASC LIMIT ?`,
        ).all(afterSessionID ?? "", limit) as Array<{ id: string; directory: string }>;
        return rows.map((row) => ({ sessionId: row.id, directory: row.directory }));
    }

    latestMessageTime(sessionID: string): number | undefined {
        const row = this.prepare(
            "SELECT MAX(time_created) AS time FROM session_message WHERE session_id = ?",
        ).get(sessionID) as { time: number | null } | undefined;
        return row?.time ?? undefined;
    }

    /** Parent links are recorded by the host before a child's first context pass. */
    isSubagent(sessionID: string): boolean | null {
        const row = this.prepare("SELECT parent_id FROM session_v2 WHERE id = ?").get(sessionID) as
            | { parent_id: string | null }
            | undefined;
        if (!row) return null;
        return typeof row.parent_id === "string" && row.parent_id.length > 0;
    }

    /**
     * The most recently updated top-level user session the host created in
     * `directory`, or undefined when there is none. Exclude children, archived
     * sessions, and Magic Context's internal runs and holders. The timer borrows
     * a user session in this directory for task context and model selection, not
     * as the parent of a hidden child.
     *
     * The directory is compared by `sameProjectDirectory`, not by SQL equality.
     * OpenCode 2 on Windows stores `D:/work/app` while the plugin's location is
     * `D:\work\app`; an exact match found no session there, and every scheduled
     * task that needs a child session was skipped. Roots are read newest first,
     * a page at a time, and the first one in this directory wins.
     */
    latestRootSessionInDirectory(directory: string): string | undefined {
        const columns = new Set(
            (this.prepare("PRAGMA table_info(session_v2)").all() as Array<{ name: string }>).map(
                (column) => column.name,
            ),
        );
        const archived = columns.has("time_archived") ? " AND time_archived IS NULL" : "";
        const order = columns.has("time_updated") ? "time_updated DESC, id DESC" : "id DESC";
        const page = this.prepare(
            `SELECT id, COALESCE(directory, '') AS directory FROM session_v2
                 WHERE parent_id IS NULL${archived}
                   AND COALESCE(json_extract(metadata, '$.magic_context'), '') NOT IN ('hidden-run', 'background-holder')
                 ORDER BY ${order} LIMIT ? OFFSET ?`,
        );
        const pageSize = 500;
        for (let offset = 0; ; offset += pageSize) {
            const rows = page.all(pageSize, offset) as Array<{ id: string; directory: string }>;
            const match = rows.find((row) => sameProjectDirectory(row.directory, directory));
            if (match) return match.id;
            if (rows.length < pageSize) return undefined;
        }
    }

    /** When the user was last active in each top-level session. The nightly task
     * that learns from recent user sessions picks them by this, so Magic Context's
     * own background runs and their holder sessions are left out. The time comes
     * from the host's messages, not from project-binding times or optional
     * activity keys in Magic Context's store. */
    rootSessionActivity(sessionIDs: readonly string[]): Map<string, number> {
        const roots = new Map<string, number>();
        for (
            let offset = 0;
            offset < sessionIDs.length;
            offset += RETROSPECTIVE_SESSION_PAGE_SIZE
        ) {
            const chunk = sessionIDs.slice(offset, offset + RETROSPECTIVE_SESSION_PAGE_SIZE);
            const rows = this.prepare(`SELECT id, ${USER_ACTIVITY_TIME_SQL} AS time FROM session_v2
                WHERE parent_id IS NULL
                  AND COALESCE(json_extract(metadata, '$.magic_context'), '') NOT IN ('hidden-run', 'background-holder')
                  AND id IN (${chunk.map(() => "?").join(",")})`).all(...chunk) as Array<{
                id: string;
                time: number | null;
            }>;
            for (const row of rows) if (row.time !== null) roots.set(row.id, row.time);
        }
        return roots;
    }

    oldestUserMessageTimesSince(
        sessionIDs: readonly string[],
        sinceMs: number,
    ): Map<string, number> {
        const result = new Map<string, number>();
        for (
            let offset = 0;
            offset < sessionIDs.length;
            offset += RETROSPECTIVE_SESSION_PAGE_SIZE
        ) {
            const chunk = sessionIDs.slice(offset, offset + RETROSPECTIVE_SESSION_PAGE_SIZE);
            const rows =
                this.prepare(`SELECT session_id, MIN(time_created) AS time FROM session_message
                WHERE type = 'user' AND time_created > ? AND session_id IN (${chunk.map(() => "?").join(",")})
                GROUP BY session_id`).all(sinceMs, ...chunk) as Array<{
                    session_id: string;
                    time: number;
                }>;
            for (const row of rows) result.set(row.session_id, row.time);
        }
        return result;
    }

    /** Timestamp-bounded retrospective read. Project only genuine user text in
     * SQLite, so assistant/tool payloads and unbounded pasted logs never enter JS. */
    retrospectiveUserPage(
        sessionID: string,
        options: {
            boundaryMs: number;
            before?: boolean;
            limit: number;
            maxChars: number;
            truncationMarker: string;
        },
    ): Array<{
        seq: number;
        time_created: number;
        text: string;
        follows_assistant_reply: number;
    }> {
        const { boundaryMs, before, limit, maxChars, truncationMarker } = options;
        if (!Number.isSafeInteger(limit) || limit < 1 || limit > 10000)
            throw new Error("Invalid page limit");
        if (!Number.isSafeInteger(maxChars) || maxChars <= truncationMarker.length)
            throw new Error("Invalid text limit");
        const direction = before ? "DESC" : "ASC";
        const head = Math.floor((maxChars - truncationMarker.length) / 2);
        const tail = maxChars - truncationMarker.length - head;
        return this.prepare(`WITH users AS (
            SELECT session_id, seq, time_created, data FROM session_message
            WHERE session_id = ? AND type = 'user' AND time_created ${before ? "<=" : ">"}
                ?
            ORDER BY time_created ${direction}, seq ${direction} LIMIT ?
        ), texts AS (
            SELECT session_id, seq, time_created, CASE
                WHEN json_extract(data, '$.synthetic') = 1 OR json_extract(data, '$.ignored') = 1 THEN ''
                WHEN json_type(data, '$.text') = 'text' THEN json_extract(data, '$.text')
                ELSE COALESCE((SELECT group_concat(json_extract(value, '$.text'), char(10))
                    FROM json_each(users.data, '$.content')
                    WHERE json_extract(value, '$.type') IN ('text', 'input_text')
                      AND COALESCE(json_extract(value, '$.synthetic'), 0) <> 1
                      AND COALESCE(json_extract(value, '$.ignored'), 0) <> 1), '') END AS text
            FROM users WHERE json_valid(data)
        ) SELECT seq, time_created, CASE WHEN length(text) > ?
            THEN substr(text, 1, ?) || ? || substr(text, -?) ELSE text END AS text,
            EXISTS (
                SELECT 1 FROM session_message assistant_reply
                 WHERE assistant_reply.session_id = texts.session_id
                   AND assistant_reply.type = 'assistant'
                   AND assistant_reply.seq < texts.seq
                   AND EXISTS (
                       SELECT 1 FROM session_message prior_user
                        WHERE prior_user.session_id = texts.session_id
                          AND prior_user.type = 'user'
                          AND prior_user.seq < assistant_reply.seq
                   )
            ) AS follows_assistant_reply
          FROM texts ORDER BY time_created ${direction}, seq ${direction}`).all(
            sessionID,
            boundaryMs,
            limit,
            maxChars,
            head,
            truncationMarker,
            tail,
        ) as Array<{
            seq: number;
            time_created: number;
            text: string;
            follows_assistant_reply: number;
        }>;
    }

    /** Count session_message rows after a sequence. This counts stored rows, not
     * model messages: it includes idle rows (OpenCode's marker that a run finished)
     * and compaction rows (checkpoints), and one stored assistant row can render as
     * several model messages, such as the assistant message plus a tool message for
     * each tool result. */
    storedRowsAfter(sessionID: string, after: number): number {
        const row = this.prepare(
            "SELECT COUNT(*) AS count FROM session_message WHERE session_id = ? AND seq > ?",
        ).get(sessionID, after) as { count: number };
        return row.count;
    }

    storedMessageCount(sessionID: string): number {
        return trackDecodeOperation("storedMessageCount", () => {
            const row = this.prepare(
                "SELECT COUNT(*) AS count FROM session_message WHERE session_id = ?",
            ).get(sessionID) as { count?: number } | undefined;
            return typeof row?.count === "number" ? row.count : 0;
        });
    }

    messageById(sessionID: string, id: string): StoreRow | null {
        return trackDecodeOperation("messageById", () => {
            const rawTypes = RAW_MESSAGE_TYPES.map(() => "?").join(", ");
            const row = this.prepare(
                `SELECT id, session_id, type, seq, time_created, data FROM session_message
                     WHERE session_id = ? AND id = ? AND type IN (${rawTypes}) LIMIT 1`,
            ).get(sessionID, id, ...RAW_MESSAGE_TYPES) as RawRow | undefined;
            return row ? (this.withParts([decode(row)])[0] ?? null) : null;
        });
    }

    /** Check membership and row revisions without loading or parsing message data. */
    messageTimeVersions(
        sessionID: string,
        ids: readonly string[],
        span?: { first: number; last: number },
    ): Map<string, V2MessageTimeVersion> {
        const versions = new Map<string, V2MessageTimeVersion>();
        // A dense retained window is cheaper to read in sequence order than as
        // thousands of primary-key probes. Sparse anchor reads still use ids.
        if (ids.length > 0 && span && span.last - span.first < ids.length * 2) {
            const wanted = new Set(ids);
            const rows =
                this.prepare(`SELECT id, type, seq, time_created AS created, time_updated AS updated
                FROM session_message WHERE session_id = ? AND seq >= ? AND seq <= ?`).all(
                    sessionID,
                    span.first,
                    span.last,
                ) as V2MessageTimeVersion[];
            for (const row of rows) if (wanted.has(row.id)) versions.set(row.id, row);
            for (const [id, version] of this.messageTimeVersions(
                sessionID,
                ids.filter((id) => !versions.has(id)),
            ))
                versions.set(id, version);
            return versions;
        }
        for (let offset = 0; offset < ids.length; offset += 500) {
            const batch = ids.slice(offset, offset + 500);
            const rows =
                this.prepare(`SELECT id, type, seq, time_created AS created, time_updated AS updated
                FROM session_message WHERE +session_id = ? AND id IN (${batch.map(() => "?").join(",")})`).all(
                    sessionID,
                    ...batch,
                ) as V2MessageTimeVersion[];
            for (const row of rows) versions.set(row.id, row);
        }
        return versions;
    }

    messageTimes(
        sessionID: string,
        ids: readonly string[],
        versions?: Map<string, V2MessageTimeVersion>,
    ): Map<string, { created?: number; completed?: number }> {
        const times = new Map<string, { created?: number; completed?: number }>();
        // Read only timing metadata for the served draft, not full stored content
        // or the session's archived history. Bound each query's parameter count.
        for (let offset = 0; offset < ids.length; offset += 500) {
            const batch = ids.slice(offset, offset + 500);
            const rows = this.prepare(messageTimesQuery(batch.length, versions !== undefined)).all(
                sessionID,
                ...batch,
            ) as Array<{
                id: string;
                created: number | null;
                completed: number | null;
                type: string;
                seq: number;
                version_created: number | null;
                version_updated: number | null;
            }>;
            for (const row of rows) {
                times.set(row.id, {
                    created: typeof row.created === "number" ? row.created : undefined,
                    completed: typeof row.completed === "number" ? row.completed : undefined,
                });
                versions?.set(row.id, {
                    id: row.id,
                    type: row.type,
                    seq: row.seq,
                    created: row.version_created,
                    updated: row.version_updated,
                });
            }
        }
        return times;
    }

    messageExistsById(sessionID: string, id: string): boolean {
        return trackDecodeOperation("messageExistsById", () => {
            const rawTypes = RAW_MESSAGE_TYPES.map(() => "?").join(", ");
            const row = this.prepare(
                `SELECT 1 FROM session_message
                     WHERE id = ? AND session_id = ? AND type IN (${rawTypes}) LIMIT 1`,
            ).get(id, sessionID, ...RAW_MESSAGE_TYPES);
            return row != null;
        });
    }

    /** Keep exact seq anchors on the read-only connection. Any external commit,
     * including a revert or a type edit with an unchanged tail, drops the memo.
     * A read transaction pins the revision and both lookups to the same snapshot.
     * Cold construction reads seq only; warm ranges never walk an earlier prefix. */
    private withOrdinalSequences<T>(sessionID: string, read: (sequences: number[]) => T): T {
        return this.db
            .transaction(() => {
                // Establish the snapshot before reading its data_version.
                this.prepare(
                    "SELECT seq FROM session_message WHERE session_id = ? ORDER BY seq DESC LIMIT 1",
                ).get(sessionID);
                const { data_version: version } = this.prepare("PRAGMA data_version").get() as {
                    data_version: number;
                };
                if (version !== this.connection.ordinalVersion) {
                    this.connection.ordinalSequences.clear();
                    this.connection.ordinalVersion = version;
                }
                let sequences = this.connection.ordinalSequences.get(sessionID);
                if (!sequences) {
                    const rows = this.prepare(`SELECT seq FROM session_message
                    WHERE session_id = ? AND type IN (${RAW_MESSAGE_TYPE_PARAMETERS}) ORDER BY seq ASC`).all(
                        sessionID,
                        ...RAW_MESSAGE_TYPES,
                    ) as { seq: number }[];
                    sequences = rows.map((row) => row.seq);
                    if (this.connection.ordinalSequences.size >= 8)
                        this.connection.ordinalSequences.clear();
                    this.connection.ordinalSequences.set(sessionID, sequences);
                }
                return read(sequences);
            })
            .deferred();
    }

    messageOrdinalById(sessionID: string, id: string): number | null {
        return trackDecodeOperation("messageOrdinalById", () =>
            this.withOrdinalSequences(sessionID, (sequences) => {
                const row = this.prepare(`SELECT seq FROM session_message
                WHERE session_id = ? AND id = ? AND type IN (${RAW_MESSAGE_TYPE_PARAMETERS}) LIMIT 1`).get(
                    sessionID,
                    id,
                    ...RAW_MESSAGE_TYPES,
                ) as { seq: number } | undefined;
                if (!row) return null;
                let low = 0;
                let high = sequences.length;
                while (low < high) {
                    const middle = (low + high) >>> 1;
                    if (sequences[middle] < row.seq) low = middle + 1;
                    else high = middle;
                }
                return sequences[low] === row.seq ? low + 1 : null;
            }),
        );
    }

    messageIdOrdinals(
        sessionID: string,
        fromOrdinal: number,
        toOrdinal: number,
    ): Map<string, number> {
        return trackDecodeOperation("messageIdOrdinals", () => {
            if (!Number.isSafeInteger(fromOrdinal) || fromOrdinal < 1)
                throw new Error("Invalid raw-message range start");
            if (!Number.isSafeInteger(toOrdinal) || toOrdinal < fromOrdinal)
                throw new Error("Invalid raw-message range end");
            return this.withOrdinalSequences(sessionID, (sequences) => {
                const anchor = sequences[fromOrdinal - 1];
                if (anchor === undefined) return new Map<string, number>();
                const rows = this.prepare(`SELECT id FROM session_message
                    WHERE session_id = ? AND seq >= ? AND type IN (${RAW_MESSAGE_TYPE_PARAMETERS})
                    ORDER BY seq ASC LIMIT ?`).all(
                    sessionID,
                    anchor,
                    ...RAW_MESSAGE_TYPES,
                    toOrdinal - fromOrdinal + 1,
                ) as { id: string }[];
                return new Map(rows.map((row, index) => [row.id, fromOrdinal + index]));
            });
        });
    }

    messageOrdinalPage(
        sessionID: string,
        after: V2MessageOrdinalAnchor | null,
        limit: number,
    ): V2MessageOrdinalEntry[] {
        return trackDecodeOperation("messageOrdinalPage", () => {
            if (!Number.isSafeInteger(limit) || limit < 1 || limit > 10000)
                throw new Error("Invalid page limit");
            const rows = (
                after
                    ? this.prepare(
                          `SELECT id, type, seq, json_valid(data) AS valid
                               FROM session_message
                               WHERE session_id = ? AND (seq > ? OR (seq = ? AND id > ?))
                               ORDER BY seq ASC, id ASC LIMIT ?`,
                      ).all(sessionID, after.timeCreated, after.timeCreated, after.id, limit)
                    : this.prepare(
                          `SELECT id, type, seq, json_valid(data) AS valid
                               FROM session_message
                               WHERE session_id = ?
                               ORDER BY seq ASC, id ASC LIMIT ?`,
                      ).all(sessionID, limit)
            ) as Array<{ id: string; type: MessageType; seq: number; valid: number }>;
            const rawTypes = new Set<MessageType>(RAW_MESSAGE_TYPES);
            return rows.map((row) => ({
                id: row.id,
                timeCreated: row.seq,
                contributesOrdinal: rawTypes.has(row.type),
                hasValidInfo: row.valid === 1,
            }));
        });
    }

    range(sessionID: string, after: number, through: number): StoreRow[] {
        return trackDecodeOperation("range", () =>
            through <= after ? [] : this.all(sessionID, after, undefined, through),
        );
    }

    /**
     * One stamp per row with `after < seq <= through`, keyed by seq, built without
     * decoding any row: the row id, its update time and the byte length of its data.
     * A row deleted, added, or rewritten in place to a different size or with a new
     * update time changes its stamp; comparing stamps row by row, not an aggregate,
     * means two such changes cannot cancel out. An assistant whose content OpenCode
     * keeps in `session_part` (see withParts) also stamps its part rows: their
     * count, newest update time and total size. An edit to a part rewrites only
     * its part row, so the message row alone would not show it. Rows without part
     * rows keep the stamp they had before part rows existed.
     */
    spanRowStamps(sessionID: string, after: number, through: number): Map<number, string> {
        if (!Number.isSafeInteger(after) || !Number.isSafeInteger(through))
            throw new Error("Invalid seq span");
        const partJoin = this.hasPartTable()
            ? `LEFT JOIN (SELECT p.message_id AS message_id, COUNT(*) AS parts,
                       MAX(p.time_updated) AS partsUpdated,
                       SUM(length(CAST(p.data AS BLOB))) AS partsBytes
                    FROM session_message s JOIN session_part p ON p.message_id = s.id
                    WHERE s.session_id = ? AND s.seq > ? AND s.seq <= ?
                    GROUP BY p.message_id) g ON g.message_id = m.id`
            : "";
        const rows = this.prepare(
            `SELECT m.seq AS seq, m.id AS id, m.time_updated AS updated,
                    length(CAST(m.data AS BLOB)) AS bytes${
                        partJoin
                            ? ", g.parts AS parts, g.partsUpdated AS partsUpdated, g.partsBytes AS partsBytes"
                            : ""
                    }
                 FROM session_message m ${partJoin}
                 WHERE m.session_id = ? AND m.seq > ? AND m.seq <= ?
                 ORDER BY m.seq ASC`,
        ).all(
            ...(partJoin ? [sessionID, after, through] : []),
            sessionID,
            after,
            through,
        ) as Array<{
            seq: number;
            id: string;
            updated: number | null;
            bytes: number | null;
            parts?: number;
            partsUpdated?: number | null;
            partsBytes?: number | null;
        }>;
        const stamps = new Map<number, string>();
        for (const row of rows)
            stamps.set(
                row.seq,
                `${row.id}\u0000${row.updated ?? ""}\u0000${row.bytes ?? ""}${
                    row.parts
                        ? `\u0000${row.parts}\u0000${row.partsUpdated ?? ""}\u0000${row.partsBytes ?? ""}`
                        : ""
                }`,
            );
        return stamps;
    }

    /** Conversational rows at or before `throughSeq`, newest first. */
    rawRowsThrough(sessionID: string, throughSeq: number, limit: number): StoreRow[] {
        return trackDecodeOperation("rawRowsThrough", () => {
            if (!Number.isSafeInteger(throughSeq)) throw new Error("Invalid seq upper bound");
            if (!Number.isSafeInteger(limit) || limit < 1 || limit > 10000)
                throw new Error("Invalid page limit");
            const rawTypes = RAW_MESSAGE_TYPES.map(() => "?").join(", ");
            return this.withParts(
                (
                    this.prepare(
                        `SELECT id, session_id, type, seq, time_created, data FROM session_message
                         WHERE session_id = ? AND type IN (${rawTypes}) AND seq <= ?
                         ORDER BY seq DESC LIMIT ?`,
                    ).all(sessionID, ...RAW_MESSAGE_TYPES, throughSeq, limit) as RawRow[]
                ).map(decode),
            );
        });
    }

    /** The ids of the conversational rows directly before one, nearest first. */
    rawIdsBefore(sessionID: string, id: string, limit: number): string[] {
        const seq = this.sequenceForId(sessionID, id);
        if (seq === undefined) return [];
        const rows = this.prepare(
            `SELECT id FROM session_message
             WHERE session_id = ? AND type IN (${RAW_MESSAGE_TYPE_PARAMETERS}) AND seq < ?
             ORDER BY seq DESC LIMIT ?`,
        ).all(sessionID, ...RAW_MESSAGE_TYPES, seq, limit) as Array<{ id: string }>;
        return rows.map((row) => row.id);
    }

    /**
     * Instruction-update rows (`type = 'system'`) at or before `throughSeq`,
     * oldest first. Only these rows are read, so a long session pays for its few
     * instruction rows rather than for its whole history.
     */
    instructionRowsThrough(sessionID: string, throughSeq: number): StoreRow[] {
        return trackDecodeOperation("instructionRowsThrough", () => {
            if (!Number.isSafeInteger(throughSeq)) throw new Error("Invalid seq upper bound");
            return (
                this.prepare(
                    `SELECT id, session_id, type, seq, time_created, data FROM session_message
                         WHERE session_id = ? AND type = 'system' AND seq <= ?
                         ORDER BY seq ASC`,
                ).all(sessionID, throughSeq) as RawRow[]
            ).map(decode);
        });
    }

    checkpointInstructionEstimate(sessionID: string) {
        return readCheckpointInstructionEstimate(this.db, sessionID);
    }

    sequenceForId(sessionID: string, id: string | null | undefined): number | undefined {
        if (!id) return undefined;
        const row = this.prepare(
            "SELECT seq FROM session_message WHERE session_id = ? AND id = ? LIMIT 1",
        ).get(sessionID, id) as { seq?: number } | undefined;
        return typeof row?.seq === "number" ? row.seq : undefined;
    }

    sequencesForIds(sessionID: string, ids: readonly string[]): Map<string, number> {
        const sequences = new Map<string, number>();
        for (let offset = 0; offset < ids.length; offset += 500) {
            const batch = ids.slice(offset, offset + 500);
            const rows = this.prepare(`SELECT id, seq FROM session_message
                WHERE +session_id = ? AND id IN (${batch.map(() => "?").join(",")})`).all(
                sessionID,
                ...batch,
            ) as { id: string; seq: number }[];
            for (const row of rows) sequences.set(row.id, row.seq);
        }
        return sequences;
    }

    /** Native synthetics are user-shaped on the wire; their store kind is unambiguous. */
    syntheticMessageIDs(sessionID: string): Set<string> {
        const rows = this.prepare(
            "SELECT id FROM session_message WHERE session_id = ? AND type = 'synthetic'",
        ).all(sessionID) as Array<{ id: string }>;
        return new Set(rows.map((row) => row.id));
    }

    /**
     * The session this one was forked from and where the fork was cut, as the
     * host recorded them (`session_v2.fork_session_id` and `fork_boundary`).
     * Null for a session that is not a fork, a store without the columns, or a
     * boundary that does not parse.
     */
    forkOrigin(sessionID: string): V2ForkOrigin | null {
        const columns = new Set(
            (this.prepare("PRAGMA table_info(session_v2)").all() as Array<{ name: string }>).map(
                (column) => column.name,
            ),
        );
        if (!columns.has("fork_session_id") || !columns.has("fork_boundary")) return null;
        const row = this.prepare(
            "SELECT fork_session_id, fork_boundary FROM session_v2 WHERE id = ?",
        ).get(sessionID) as
            | { fork_session_id: string | null; fork_boundary: string | null }
            | undefined;
        if (!row?.fork_session_id || !row.fork_boundary) return null;
        try {
            const boundary = JSON.parse(row.fork_boundary) as {
                type?: unknown;
                messageID?: unknown;
            };
            if (
                (boundary.type !== "before" && boundary.type !== "through") ||
                typeof boundary.messageID !== "string" ||
                boundary.messageID.length === 0
            )
                return null;
            return {
                parentSessionID: row.fork_session_id,
                boundary: { type: boundary.type, messageID: boundary.messageID },
            };
        } catch {
            return null;
        }
    }

    /** Read the cutoff and suffix with one retained row to prove the view after commit. */
    revertSuffix(sessionID: string, cutoff: string, limit: number): V2RevertSuffix | undefined {
        const rows = this.prepare(
            `WITH target AS (SELECT seq FROM session_message WHERE session_id = ? AND id = ?),
                  preceding AS (SELECT MAX(seq) AS seq FROM session_message
                                 WHERE session_id = ? AND seq < (SELECT seq FROM target))
             SELECT id, seq FROM session_message
             WHERE session_id = ? AND seq >= (SELECT seq FROM preceding)
             ORDER BY seq ASC LIMIT ?`,
        ).all(sessionID, cutoff, sessionID, sessionID, limit + 2) as Array<{
            id: string;
            seq: number;
        }>;
        const [predecessor, boundary] = rows;
        if (!predecessor || boundary?.id !== cutoff || rows.length > limit + 1) return undefined;
        return { predecessor, messageIDs: rows.slice(1).map(({ id }) => id) };
    }

    /**
     * The `seq` of the last row before `cutoff`: null when `cutoff` is the
     * session's first row, undefined when the session has no such row.
     */
    sequenceBefore(sessionID: string, cutoff: string): number | null | undefined {
        const row = this.prepare(
            `WITH target AS (SELECT seq FROM session_message WHERE session_id = ? AND id = ?)
             SELECT (SELECT seq FROM target) AS target,
                    (SELECT MAX(seq) FROM session_message
                      WHERE session_id = ? AND seq < (SELECT seq FROM target)) AS before`,
        ).get(sessionID, cutoff, sessionID) as
            | { target: number | null; before: number | null }
            | undefined;
        if (typeof row?.target !== "number") return undefined;
        return typeof row.before === "number" ? row.before : null;
    }

    /** The highest row `seq` below `seq` in the session, or null when there is none. */
    highestSequenceBelow(sessionID: string, seq: number): number | null {
        const row = this.prepare(
            "SELECT MAX(seq) AS seq FROM session_message WHERE session_id = ? AND seq < ?",
        ).get(sessionID, seq) as { seq: number | null } | undefined;
        return typeof row?.seq === "number" ? row.seq : null;
    }

    /** Check the retained row and missing suffix in one SQLite read snapshot. */
    removedRevertMessages(sessionID: string, suffix: V2RevertSuffix): Set<string> | undefined {
        const { predecessor, messageIDs } = suffix;
        const result = this.prepare(
            `SELECT CASE WHEN EXISTS (SELECT 1 FROM session_v2 WHERE id = ?)
                          AND EXISTS (SELECT 1 FROM session_message
                                      WHERE session_id = ? AND id = ? AND seq = ?)
                         THEN (SELECT json_group_array(value) FROM json_each(?) AS staged
                               WHERE NOT EXISTS (SELECT 1 FROM session_message AS retained
                                                 WHERE retained.session_id = ? AND retained.id = staged.value))
                    END AS missing`,
        ).get(
            sessionID,
            sessionID,
            predecessor.id,
            predecessor.seq,
            JSON.stringify(messageIDs),
            sessionID,
        ) as { missing: string | null };
        return result.missing === null
            ? undefined
            : new Set(JSON.parse(result.missing) as string[]);
    }

    /** Whether the host still has a session row for this id. */
    sessionExists(sessionID: string): boolean {
        return this.prepare("SELECT 1 FROM session_v2 WHERE id = ?").get(sessionID) != null;
    }

    /**
     * Identity columns of every row of a session up to and including `throughSeq`,
     * in seq order, without decoding any message body.
     */
    rowStampsThrough(sessionID: string, throughSeq: number, after?: number): V2RowStamp[] {
        if (after !== undefined)
            return this.prepare(
                `SELECT id, type, seq, time_created FROM session_message
                     WHERE session_id = ? AND seq > ? AND seq <= ? ORDER BY seq ASC`,
            ).all(sessionID, after, throughSeq) as V2RowStamp[];
        return this.prepare(
            `SELECT id, type, seq, time_created FROM session_message
                 WHERE session_id = ? AND seq <= ? ORDER BY seq ASC`,
        ).all(sessionID, throughSeq) as V2RowStamp[];
    }

    /** Exact body equality for candidate fork pairs, without decoding or returning the bodies. */
    matchingForkBodies(parentID: string, forkID: string, throughSeq: number): Map<string, string> {
        // Assistant content may be in a separate host table. Compare both ways:
        // a missing, changed or extra part makes this pair unfit for inheritance.
        const matchParts = this.hasPartTable()
            ? `
               AND NOT EXISTS (
                   SELECT ordinal, type, call_id, data FROM session_part WHERE message_id = p.id
                   EXCEPT SELECT ordinal, type, call_id, data FROM session_part WHERE message_id = f.id
               ) AND NOT EXISTS (
                   SELECT ordinal, type, call_id, data FROM session_part WHERE message_id = f.id
                   EXCEPT SELECT ordinal, type, call_id, data FROM session_part WHERE message_id = p.id
               )`
            : "";
        const rows = this.prepare(
            `SELECT p.id AS parentId, f.id AS forkId FROM session_message p JOIN session_message f ON f.seq = p.seq
             WHERE p.session_id = ? AND f.session_id = ? AND p.seq <= ?
               AND p.type = f.type AND p.time_created = f.time_created AND p.data = f.data${matchParts}`,
        ).all(parentID, forkID, throughSeq) as { parentId: string; forkId: string }[];
        return new Map(rows.map(({ parentId, forkId }) => [parentId, forkId]));
    }

    /** Step through counted rows without reading past the consumer's decision. */
    *iterateRawMessageRange(sessionID: string, from: number, to: number): Iterable<StoreRow> {
        if (!Number.isSafeInteger(from) || !Number.isSafeInteger(to) || from < 1 || to < from)
            return;
        // OpenCode 2.0.22 and 2.1.0 report SQLite API misuse when
        // a consumer stops early and closes a native statement iterator.
        let anchor: RawMessageOrdinalAnchor | undefined;
        for (let after = from - 1; after < to; after += 1) {
            const [row] = this.messagePage(sessionID, after, 1, to, anchor);
            if (!row) return;
            anchor = { id: row.id, timeCreated: row.time_created ?? 0 };
            yield row;
        }
    }

    /** Identify suffix replacement without reading any message bodies. */
    messageCountAndNewestId(sessionID: string): [number, string | null] {
        const row = this.prepare(`SELECT COUNT(*) AS count, (
                SELECT id FROM session_message WHERE session_id = ? ORDER BY seq DESC LIMIT 1
            ) AS newestId FROM session_message WHERE session_id = ?`).get(sessionID, sessionID) as {
            count: number;
            newestId: string | null;
        };
        return [row.count, row.newestId];
    }

    latestSequenceForIds(sessionID: string, ids: readonly string[]): number {
        let latest = -1;
        for (let offset = 0; offset < ids.length; offset += 500) {
            const chunk = ids.slice(offset, offset + 500);
            const row = this.prepare(
                `SELECT MAX(seq) AS seq FROM session_message
                     WHERE session_id = ? AND id IN (${chunk.map(() => "?").join(", ")})`,
            ).get(sessionID, ...chunk) as { seq?: number | null } | undefined;
            if (typeof row?.seq === "number") latest = Math.max(latest, row.seq);
        }
        return latest;
    }

    private compactionByStatus(
        sessionID: string,
        status: "completed" | "running",
    ): StoreRow<"compaction"> | undefined {
        const row =
            this.prepare(`SELECT id, session_id, type, seq, time_created, data FROM session_message
                WHERE session_id = ? AND type = 'compaction'
                  AND json_extract(data, '$.status') = ?
                ORDER BY seq DESC LIMIT 1`).get(sessionID, status) as RawRow | undefined;
        return row ? (decode(row) as StoreRow<"compaction">) : undefined;
    }

    // Only a completed compaction is a stable history boundary; a running or
    // failed compaction must not hide rows from the active context.
    latestCompaction(sessionID: string): StoreRow<"compaction"> | undefined {
        return trackDecodeOperation("latestCompaction", () =>
            this.compactionByStatus(sessionID, "completed"),
        );
    }

    latestRunningCompaction(sessionID: string): StoreRow<"compaction"> | undefined {
        return trackDecodeOperation("latestRunningCompaction", () =>
            this.compactionByStatus(sessionID, "running"),
        );
    }

    idleRows(sessionID: string, after = -1): StoreRow<"idle">[] {
        return trackDecodeOperation(
            "idleRows",
            () => this.all(sessionID, after, "idle") as StoreRow<"idle">[],
        );
    }

    earliestSequence(sessionID: string): number | undefined {
        const row = this.prepare(
            "SELECT MIN(seq) AS seq FROM session_message WHERE session_id = ?",
        ).get(sessionID) as { seq: number | null } | undefined;
        return typeof row?.seq === "number" ? row.seq : undefined;
    }

    latestSequence(sessionID: string): number {
        const row = this.prepare(
            "SELECT MAX(seq) AS seq FROM session_message WHERE session_id = ?",
        ).get(sessionID) as { seq: number | null } | undefined;
        return typeof row?.seq === "number" ? row.seq : -1;
    }

    assistantSince(sessionID: string, afterSeq: number): StoreRow<"assistant">[] {
        return trackDecodeOperation("assistantSince", () => {
            const rows =
                this.prepare(`SELECT id, session_id, type, seq, time_created, data FROM session_message
                    WHERE session_id = ? AND type = 'assistant' AND seq > ?
                    ORDER BY seq ASC`).all(sessionID, afterSeq) as RawRow[];
            return this.withParts(rows.map(decode)) as StoreRow<"assistant">[];
        });
    }

    latestAssistant(sessionID: string): StoreRow<"assistant"> | undefined {
        return trackDecodeOperation("latestAssistant", () => {
            const row =
                this.prepare(`SELECT id, session_id, type, seq, time_created, data FROM session_message
                    WHERE session_id = ? AND type = 'assistant'
                    ORDER BY seq DESC LIMIT 1`).get(sessionID) as RawRow | undefined;
            return row ? (this.withParts([decode(row)])[0] as StoreRow<"assistant">) : undefined;
        });
    }

    latestIdle(sessionID: string): StoreRow<"idle"> | undefined {
        return trackDecodeOperation("latestIdle", () => {
            const row =
                this.prepare(`SELECT id, session_id, type, seq, time_created, data FROM session_message
                    WHERE session_id = ? AND type = 'idle'
                    ORDER BY seq DESC LIMIT 1`).get(sessionID) as RawRow | undefined;
            return row ? (decode(row) as StoreRow<"idle">) : undefined;
        });
    }

    /** Include the completed checkpoint itself, matching the host history cut. */
    window(sessionID: string): StoreRow[] {
        return trackDecodeOperation("window", () =>
            this.db
                .transaction(() => {
                    const cut = this.latestCompaction(sessionID);
                    return this.all(sessionID, cut ? cut.seq - 1 : -1);
                })
                .deferred(),
        );
    }

    /**
     * Read every retained row only for conversions between store generations and
     * explicit diagnostics, because those operations need every part payload.
     * Context passes use messagePage, messageCount, and range instead.
     */
    history(sessionID: string): StoreRow[] {
        return trackDecodeOperation("history", () => this.all(sessionID, -1));
    }

    private all(
        sessionID: string,
        after: number,
        type?: MessageType,
        through?: number,
    ): StoreRow[] {
        const rows: StoreRow[] = [];
        for (;;) {
            const page = this.page(sessionID, { after, through, type });
            rows.push(...page.rows);
            if (page.rows.length < 100 || page.cursor === undefined) return rows;
            after = page.cursor;
        }
    }
}
