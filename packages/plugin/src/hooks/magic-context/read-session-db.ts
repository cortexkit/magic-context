import { getHarness, harnessOwnsOpenCodeStore } from "../../shared/harness";
import { log } from "../../shared/logger";
import {
    assertOpenCodeStoreGeneration,
    claimOpenCodeDbDiagnosticOnce,
    clearOpenCodeDbReadFailure,
    type OpenCodeDbPathResolution,
    type OpenCodeHostGeneration,
    openCodeDbPathExists,
    recordOpenCodeDbReadFailure,
    resolveOpenCodeDbPath,
} from "../../shared/opencode-db-path";
import { Database } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import { forgetRawSessionOrdinalWatermark, forgetRawSessionSummaryRows } from "./read-session-raw";

interface RawCountRow {
    count?: number;
}

interface AssistantAwaitingToolsRow {
    id?: string;
    finish?: string | null;
    timeCreated?: number;
}

interface ExistenceRow {
    one?: number;
}

interface PartDataRow {
    data?: string | null;
}

interface PersistedMessageRow {
    id?: string;
    data?: string;
}

export interface LatestPersistedMessage {
    id: string;
    role: string;
    parentID?: string;
    completedAt?: number;
    error?: unknown;
}

/**
 * Whether this process may read the OpenCode session database and it exists.
 * A Pi or OMP process never reads OpenCode's store (see harnessOwnsOpenCodeStore),
 * so it reports the store as absent there, exactly as on a Pi-only install.
 */
export function openCodeDbExists(generation: OpenCodeHostGeneration = "v1"): boolean {
    return harnessOwnsOpenCodeStore() && openCodeDbPathExists(resolveOpenCodeDbPath(generation));
}

// One cached read-only handle per store generation. The v1 handle serves every
// OpenCode 1 reader in this module; the v2 handle serves only the readers that
// also know the OpenCode 2 schema.
const cachedReadOnlyDbs: Record<OpenCodeHostGeneration, { path: string; db: Database } | null> = {
    v1: null,
    v2: null,
};

function closeCachedReadOnlyDb(generation: OpenCodeHostGeneration): void {
    const cached = cachedReadOnlyDbs[generation];
    if (!cached) {
        return;
    }

    try {
        closeQuietly(cached.db);
    } catch (error) {
        log("[magic-context] failed to close cached OpenCode read-only DB:", error);
    } finally {
        cachedReadOnlyDbs[generation] = null;
    }
}

function getReadOnlySessionDb(generation: OpenCodeHostGeneration = "v1"): Database {
    if (!harnessOwnsOpenCodeStore()) {
        throw new Error(
            "OpenCode session database is not readable from a Pi-compatible process; its history lives in Pi sessions",
        );
    }
    const resolution = resolveOpenCodeDbPath(generation);
    const dbPath = resolution.path;
    if (!openCodeDbPathExists(resolution)) {
        throw new Error(
            `OpenCode session database is unavailable at ${dbPath} (source=${resolution.source})`,
        );
    }
    const cached = cachedReadOnlyDbs[generation];
    if (cached?.path === dbPath) {
        return cached.db;
    }

    closeCachedReadOnlyDb(generation);
    const db = new Database(dbPath, { readonly: true });
    try {
        assertOpenCodeStoreGeneration(db, generation, dbPath);
    } catch (error) {
        closeQuietly(db);
        throw error;
    }
    cachedReadOnlyDbs[generation] = { path: dbPath, db };
    clearOpenCodeDbReadFailure();
    return db;
}

export function withReadOnlySessionDb<T>(
    fn: (db: Database) => T,
    generation: OpenCodeHostGeneration = "v1",
): T {
    return fn(getReadOnlySessionDb(generation));
}

// Intentional: exported for tests; production relies on process-exit cleanup (same as closeDatabase)
export function closeReadOnlySessionDb(): void {
    closeCachedReadOnlyDb("v1");
    closeCachedReadOnlyDb("v2");
}

export function getRawSessionMessageCountFromDb(db: Database, sessionId: string): number {
    // Exclude compaction summary messages injected by magic-context.
    // These are structural markers for OpenCode's filterCompacted, not real user/assistant content.
    // Use COALESCE to handle NULL json_extract results (messages without summary/finish fields).
    const row = db
        .prepare(
            `SELECT COUNT(*) as count FROM message WHERE session_id = ?
             AND NOT (COALESCE(json_extract(data, '$.summary'), 0) = 1
                      AND COALESCE(json_extract(data, '$.finish'), '') = 'stop')`,
        )
        .get(sessionId) as RawCountRow | null;
    return typeof row?.count === "number" ? row.count : 0;
}

interface TurnStateMessage {
    info: Record<string, unknown>;
    parts: readonly unknown[];
}

interface TrackedMessage {
    id: string;
    role: string;
    timeCreated: number;
    finish?: string;
    parts: Map<string, unknown>;
}

interface TrackedSession {
    messages: Map<string, TrackedMessage>;
    sequence: number;
}

const trackedSessions = new Map<string, TrackedSession>();
const pendingParts = new Map<string, Map<string, Map<string, unknown>>>();
let probeLogObserverForTests: ((message: string) => void) | undefined;

function asRecord(value: unknown): Record<string, unknown> | null {
    return value !== null && typeof value === "object" ? (value as Record<string, unknown>) : null;
}

function truthyStoredFlag(value: unknown): boolean {
    return value === true || value === 1 || value === "true";
}

function isMachineGeneratedPart(value: unknown): boolean {
    const part = asRecord(value);
    if (!part) return false;
    const metadata = asRecord(part.metadata);
    const marker = asRecord(metadata?.marker);
    return (
        truthyStoredFlag(part.synthetic) ||
        truthyStoredFlag(part.ignored) ||
        (marker !== null && marker.kind !== null && marker.kind !== undefined)
    );
}

function messageTimeCreated(message: TurnStateMessage, fallback: number): number {
    const time = asRecord(message.info.time);
    return typeof time?.created === "number" ? time.created : fallback;
}

function latestMessageByRole(
    messages: readonly TurnStateMessage[],
    role: "assistant" | "user",
    realUserOnly = false,
): { message: TurnStateMessage; timeCreated: number } | null {
    let latest: { message: TurnStateMessage; timeCreated: number; index: number } | null = null;
    for (const [index, message] of messages.entries()) {
        if (message.info.role !== role) continue;
        if (
            realUserOnly &&
            message.parts.length > 0 &&
            message.parts.every(isMachineGeneratedPart)
        ) {
            continue;
        }
        const timeCreated = messageTimeCreated(message, index);
        if (
            latest === null ||
            timeCreated > latest.timeCreated ||
            (timeCreated === latest.timeCreated && index > latest.index)
        ) {
            latest = { message, timeCreated, index };
        }
    }
    return latest;
}

/** Return whether the latest assistant is still waiting for local tool execution. */
export function assistantAwaitingToolsFromMessages(messages: readonly TurnStateMessage[]): boolean {
    const latestAssistant = latestMessageByRole(messages, "assistant");
    if (!latestAssistant) return false;
    const assistantTime = asRecord(latestAssistant.message.info.time);
    if (typeof assistantTime?.created !== "number") return false;
    const latestRealUser = latestMessageByRole(messages, "user", true);
    if (latestRealUser && latestRealUser.timeCreated > latestAssistant.timeCreated) return false;
    if (latestAssistant.message.info.finish === "tool-calls") return true;
    return latestAssistant.message.parts.some((value) => {
        const part = asRecord(value);
        return part?.type === "tool" && part.providerExecuted !== true;
    });
}

/** Apply the notice-hold predicate to an in-memory OpenCode message array. */
export function shouldHoldIgnoredNotificationFromMessages(
    messages: readonly TurnStateMessage[],
): boolean {
    if (assistantAwaitingToolsFromMessages(messages)) return true;
    const latestAssistant = latestMessageByRole(messages, "assistant");
    if (latestAssistant) {
        const finish = latestAssistant.message.info.finish;
        if (typeof finish !== "string" || finish.length === 0) return true;
        if (finish === "tool-calls" || finish === "unknown") return true;
    }
    const latestRealUser = latestMessageByRole(messages, "user", true);
    return (
        latestRealUser !== null && latestRealUser.timeCreated > (latestAssistant?.timeCreated ?? -1)
    );
}

function trackedMessages(session: TrackedSession): TurnStateMessage[] {
    let assistant: TrackedMessage | undefined;
    let user: TrackedMessage | undefined;
    for (const message of session.messages.values()) {
        if (
            message.role === "assistant" &&
            (!assistant || message.timeCreated >= assistant.timeCreated)
        )
            assistant = message;
        if (
            message.role === "user" &&
            (!user || message.timeCreated >= user.timeCreated) &&
            (message.parts.size === 0 || ![...message.parts.values()].every(isMachineGeneratedPart))
        )
            user = message;
    }
    // Retain historical flags so removal of the newest row reveals the same
    // predecessor, but construct only the two rows the turn predicates inspect.
    return [user, assistant]
        .filter((message): message is TrackedMessage => !!message)
        .map((message) => ({
            info: {
                id: message.id,
                role: message.role,
                time: { created: message.timeCreated },
                ...(message.finish === undefined ? {} : { finish: message.finish }),
            },
            parts: [...message.parts.values()],
        }));
}

/** OpenCode's session.error omits its assistant ID; the turn events carry it. */
export function latestTrackedOpenCodeAssistantId(sessionId: string): string | undefined {
    let latest: string | undefined;
    for (const message of trackedSessions.get(sessionId)?.messages.values() ?? []) {
        if (message.role === "assistant" && (!latest || message.id > latest)) latest = message.id;
    }
    return latest;
}

function turnStatePart(part: Record<string, unknown>): unknown {
    const marker = asRecord(asRecord(part.metadata)?.marker);
    return {
        type: part.type === "tool" ? "tool" : undefined,
        providerExecuted: part.providerExecuted === true,
        synthetic: truthyStoredFlag(part.synthetic),
        ignored: truthyStoredFlag(part.ignored),
        ...(marker?.kind !== null && marker?.kind !== undefined
            ? { metadata: { marker: { kind: true } } }
            : {}),
    };
}

function pendingMessageParts(sessionId: string, messageId: string): Map<string, unknown> {
    return pendingParts.get(sessionId)?.get(messageId) ?? new Map<string, unknown>();
}

/** Track OpenCode events so turn-state checks work when no message array is directly available. */
export function observeOpenCodeTurnEvent(type: string, properties: unknown): void {
    const props = asRecord(properties);
    if (!props) return;
    if (type === "message.removed" && typeof props.sessionID === "string")
        forgetRawSessionOrdinalWatermark(props.sessionID);
    if (type === "session.deleted" && typeof props.sessionID === "string")
        forgetRawSessionSummaryRows(props.sessionID);

    if (type === "message.part.updated") {
        const part = asRecord(props.part);
        if (
            !part ||
            typeof part.sessionID !== "string" ||
            typeof part.messageID !== "string" ||
            typeof part.id !== "string"
        ) {
            return;
        }
        const tracked = trackedSessions.get(part.sessionID)?.messages.get(part.messageID);
        if (tracked) {
            tracked.parts.set(part.id, turnStatePart(part));
            return;
        }
        let byMessage = pendingParts.get(part.sessionID);
        if (!byMessage) {
            byMessage = new Map();
            pendingParts.set(part.sessionID, byMessage);
        }
        let parts = byMessage.get(part.messageID);
        if (!parts) {
            parts = new Map();
            byMessage.set(part.messageID, parts);
        }
        parts.set(part.id, turnStatePart(part));
        return;
    }

    if (type === "message.updated") {
        const info = asRecord(props.info);
        const time = asRecord(info?.time);
        if (
            !info ||
            (info.role !== "assistant" && info.role !== "user") ||
            typeof info.sessionID !== "string" ||
            typeof info.id !== "string"
        ) {
            return;
        }
        let session = trackedSessions.get(info.sessionID);
        if (!session) {
            session = { messages: new Map(), sequence: 0 };
            trackedSessions.set(info.sessionID, session);
        }
        session.sequence += 1;
        const existing = session.messages.get(info.id);
        session.messages.set(info.id, {
            id: info.id,
            role: info.role,
            timeCreated:
                typeof time?.created === "number"
                    ? time.created
                    : (existing?.timeCreated ?? session.sequence),
            ...(typeof info.finish === "string" ? { finish: info.finish } : {}),
            parts: existing?.parts ?? pendingMessageParts(info.sessionID, info.id),
        });
        pendingParts.get(info.sessionID)?.delete(info.id);
        return;
    }

    if (type === "message.removed") {
        if (typeof props.sessionID === "string" && typeof props.messageID === "string") {
            trackedSessions.get(props.sessionID)?.messages.delete(props.messageID);
            pendingParts.get(props.sessionID)?.delete(props.messageID);
        }
        return;
    }

    if (type === "session.deleted" && typeof props.sessionID === "string") {
        clearTrackedOpenCodeSession(props.sessionID);
    }
}

export function clearTrackedOpenCodeSession(sessionId: string): void {
    trackedSessions.delete(sessionId);
    pendingParts.delete(sessionId);
}

function logProbeFailureOnce(resolution: OpenCodeDbPathResolution, error: unknown): void {
    const failure = recordOpenCodeDbReadFailure(resolution, error);
    if (!claimOpenCodeDbDiagnosticOnce("session-state-probe", resolution)) return;
    const message = `[magic-context] OpenCode DB probe failed: path=${resolution.path} source=${resolution.source} cause=${failure.message}`;
    probeLogObserverForTests?.(message);
    log(message);
}

function resolvedDbIsAvailable(): {
    resolution: OpenCodeDbPathResolution;
    available: boolean;
} {
    const resolution = resolveOpenCodeDbPath();
    if (!harnessOwnsOpenCodeStore()) return { resolution, available: false };
    const available = openCodeDbPathExists(resolution);
    if (available) clearOpenCodeDbReadFailure(resolution.path);
    else logProbeFailureOnce(resolution, "opencode_db_missing");
    return { resolution, available };
}

export function assistantAwaitingTools(_deps: unknown, sessionId: string): boolean {
    const availability = resolvedDbIsAvailable();
    const tracked = trackedSessions.get(sessionId);
    if (tracked) return assistantAwaitingToolsFromMessages(trackedMessages(tracked));
    if (!availability.available) return false;
    try {
        return withReadOnlySessionDb((db) => assistantAwaitingToolsFromOpenCodeDb(db, sessionId));
    } catch (error) {
        logProbeFailureOnce(availability.resolution, error);
        return false;
    }
}

export const __openCodeTurnStateTest = {
    retainedPartBytes(): number {
        let bytes = 0;
        for (const session of trackedSessions.values())
            for (const message of session.messages.values())
                for (const part of message.parts.values()) bytes += JSON.stringify(part).length;
        for (const session of pendingParts.values())
            for (const message of session.values())
                for (const part of message.values()) bytes += JSON.stringify(part).length;
        return bytes;
    },
    reset(): void {
        trackedSessions.clear();
        pendingParts.clear();
        probeLogObserverForTests = undefined;
    },
    setLogObserver(observer: (message: string) => void): void {
        probeLogObserverForTests = observer;
    },
};

/**
 * Whether a noReply/ignored status notice must be held instead of appended.
 *
 * `assistantAwaitingTools` only covers an assistant waiting on tools, and it releases
 * when a newer real user message exists. Notices require a stronger guard:
 * OpenCode's MessageV2.latest is role-based and does not skip
 * ignored rows, so a notice that becomes the newest user row while a run
 * is starting or in flight makes the loop-exit parentID check fail and
 * can fire a phantom generation. Hold whenever a run is in flight or an
 * unanswered real user prompt exists.
 */
export function shouldHoldIgnoredNotificationFromOpenCodeDb(
    db: Database,
    sessionId: string,
): boolean {
    if (assistantAwaitingToolsFromOpenCodeDb(db, sessionId)) return true;
    if (hasUnfinishedAssistant(db, sessionId)) return true;
    if (hasUnansweredRealUser(db, sessionId)) return true;
    return false;
}

export function shouldHoldIgnoredNotification(sessionId: string): boolean {
    if (process.env.MAGIC_CONTEXT_NOTICE_GATE === "bypass") return false;
    if (process.env.MAGIC_CONTEXT_NOTICE_GATE === "hold") return true;
    const availability = resolvedDbIsAvailable();
    const tracked = trackedSessions.get(sessionId);
    if (tracked) return shouldHoldIgnoredNotificationFromMessages(trackedMessages(tracked));
    if (!availability.available) return false;
    try {
        return withReadOnlySessionDb((db) =>
            shouldHoldIgnoredNotificationFromOpenCodeDb(db, sessionId),
        );
    } catch (error) {
        logProbeFailureOnce(availability.resolution, error);
        return false;
    }
}

export function assistantAwaitingToolsFromOpenCodeDb(db: Database, sessionId: string): boolean {
    const latestAssistant = latestAssistantRow(db, sessionId);

    if (typeof latestAssistant?.id !== "string") return false;
    if (hasNewerRealUserMessage(db, sessionId, latestAssistant.timeCreated)) return false;
    if (latestAssistant.finish === "tool-calls") return true;

    // Keep the session check for cross-session safety, but disqualify it from
    // index selection so the bounded message-id predicate drives the stock index.
    const partRows = db
        .prepare(
            "SELECT data FROM part WHERE +session_id = ? AND likelihood(message_id = ?, 0.000001)",
        )
        .all(sessionId, latestAssistant.id) as PartDataRow[];

    return partRows.some((row) => {
        if (typeof row.data !== "string" || row.data.length === 0) return false;
        try {
            const part = JSON.parse(row.data) as Record<string, unknown>;
            return part.type === "tool" && part.providerExecuted !== true;
        } catch {
            return false;
        }
    });
}

export function latestPersistedMessageForRecovery(
    sessionId: string,
): LatestPersistedMessage | null {
    return withReadOnlySessionDb((db) => {
        const row = db
            .prepare(
                `SELECT id, data
                   FROM message
                  WHERE session_id = ?
                  ORDER BY time_created DESC, id DESC
                  LIMIT 1`,
            )
            .get(sessionId) as PersistedMessageRow | null;
        if (typeof row?.id !== "string" || typeof row.data !== "string") return null;
        try {
            const data = JSON.parse(row.data) as Record<string, unknown>;
            if (typeof data.role !== "string") return null;
            const time =
                data.time && typeof data.time === "object"
                    ? (data.time as Record<string, unknown>)
                    : null;
            return {
                id: row.id,
                role: data.role,
                ...(typeof data.parentID === "string" ? { parentID: data.parentID } : {}),
                ...(typeof time?.completed === "number" ? { completedAt: time.completed } : {}),
                ...(data.error === undefined ? {} : { error: data.error }),
            };
        } catch {
            return null;
        }
    });
}

/** The real-user turn anchor used by thinking recovery, without reading text
 * payloads. Synthetic users and tool-result-only carriers cannot own a turn. */
export function latestRealUserTurnIdFromOpenCodeDb(sessionId: string): string | undefined {
    try {
        return (
            withReadOnlySessionDb((db) => {
                const row = db
                    .prepare(`SELECT m.id FROM message m
                WHERE m.session_id = ? AND json_extract(m.data, '$.role') = 'user'
                  AND COALESCE(json_type(m.data, '$.synthetic'), 'null') != 'true'
                  AND m.id NOT LIKE 'synth-user-%'
                  AND NOT (EXISTS (SELECT 1 FROM part p WHERE p.message_id = m.id)
                    AND NOT EXISTS (SELECT 1 FROM part p WHERE p.message_id = m.id
                      AND COALESCE(json_type(p.data, '$.synthetic'), 'null') != 'true'
                      AND COALESCE(json_type(p.data, '$.ignored'), 'null') != 'true'
                      AND COALESCE(json_extract(p.data, '$.type'), '') NOT IN
                          ('tool_result', 'toolResult', 'tool-result')))
                ORDER BY m.time_created DESC, m.id DESC LIMIT 1`)
                    .get(sessionId) as { id?: unknown } | null;
                return typeof row?.id === "string" ? row.id : undefined;
            }) ?? undefined
        );
    } catch {
        // An unavailable or differently shaped host store is not proof of a turn.
        return undefined;
    }
}

export function hasNewerRealUserMessage(
    db: Database,
    sessionId: string,
    latestAssistantTimeCreated: unknown,
): boolean {
    if (typeof latestAssistantTimeCreated !== "number") return false;
    const row = db
        .prepare(
            `SELECT 1 as one
             FROM message m
             WHERE m.session_id = ?
               AND m.time_created > ?
               AND json_extract(m.data, '$.role') = 'user'
               AND NOT (
                 EXISTS (SELECT 1 FROM part p WHERE p.message_id = m.id)
                 AND NOT EXISTS (
                   SELECT 1 FROM part p
                   WHERE p.message_id = m.id
                     AND COALESCE(json_extract(p.data, '$.synthetic'), 0) NOT IN (1, 'true')
                     AND json_extract(p.data, '$.metadata.marker.kind') IS NULL
                     AND COALESCE(json_extract(p.data, '$.ignored'), 0) NOT IN (1, 'true')
                 )
               )
             LIMIT 1`,
        )
        .get(sessionId, latestAssistantTimeCreated) as ExistenceRow | null;
    // OpenCode persists synthetic as an annotation on the PART row's data, never
    // on the message row. So separating injected from real user messages requires
    // a part join. A user message is injected iff it HAS at least one part AND
    // EVERY part is machine-generated — where a part is machine-generated if it
    // carries either synthetic=true, a marker part (metadata.marker.kind), or
    // an ignored flag. Marker parts are deliberately NON-synthetic so the TUI
    // renders them as visible system-event lines; they are identified
    // structurally. Ignored parts are dropped by opencode's own model-facing
    // serializer (message-v2.ts:206): an ignored text part is never pushed into
    // the model-facing message, so a message whose parts are all ignored cannot
    // constitute a real user turn. ALL-parts semantics is load-bearing: a real
    // operator prompt may include a synthetic `agent` part from an @mention —
    // classifying that as injected would leave the assistant tool-wait predicate
    // active despite genuine human input. The EXISTS guard on part rows is the
    // vacuous-ALL fence: a partless message satisfies "every part is machine-generated"
    // trivially, so it must count as real.
    return row?.one === 1;
}

function latestAssistantRow(db: Database, sessionId: string): AssistantAwaitingToolsRow | null {
    return db
        .prepare(
            `SELECT id,
                    json_extract(data, '$.finish') as finish,
                    time_created as timeCreated
             FROM message
             WHERE session_id = ?
               AND json_extract(data, '$.role') = 'assistant'
             ORDER BY time_created DESC
             LIMIT 1`,
        )
        .get(sessionId) as AssistantAwaitingToolsRow | null;
}

function hasUnfinishedAssistant(db: Database, sessionId: string): boolean {
    const latestAssistant = latestAssistantRow(db, sessionId);
    if (typeof latestAssistant?.id !== "string") return false;
    const finish = latestAssistant.finish;
    if (typeof finish !== "string" || finish.length === 0) return true;
    return finish === "tool-calls" || finish === "unknown";
}

function hasUnansweredRealUser(db: Database, sessionId: string): boolean {
    const latestAssistant = latestAssistantRow(db, sessionId);
    const latestAssistantTime =
        typeof latestAssistant?.timeCreated === "number" ? latestAssistant.timeCreated : -1;
    return hasNewerRealUserMessage(db, sessionId, latestAssistantTime);
}

interface AssistantModelRow {
    providerID?: string;
    modelID?: string;
}

/**
 * Read the provider/model of the most recent assistant message for a session
 * directly from OpenCode's SQLite DB. Used as a fallback when the in-memory
 * `liveModelBySession` map is empty — for example when `/ctx-status` is invoked
 * before any transform pass has populated the map after restart.
 *
 * Returns null for brand-new sessions with no assistant turn yet.
 */
interface MessageTimeRow {
    id?: string;
    time_created?: number;
}

/**
 * Resolve `time_created` (ms since epoch) for a set of OpenCode message IDs.
 * Returns a Map keyed by message ID. Missing IDs are simply omitted.
 *
 * Used by temporal-awareness to map compartment start/end message IDs to
 * wall-clock dates for `## start-end · date · title` headings in
 * `<session-history>`.
 *
 * An OpenCode 2 process reads its own store (native, or a v1 store the 2.x host
 * migrated) from `session_message`, the table the v2 store reader uses. Reading
 * the v1 `message` table there either refuses on the store-generation guard (a
 * native v2 store) or reads rows the 2.x host no longer writes (a migrated one).
 */
export function getMessageTimesFromOpenCodeDb(
    sessionId: string,
    messageIds: readonly string[],
): Map<string, number> {
    const result = new Map<string, number>();
    if (messageIds.length === 0 || !harnessOwnsOpenCodeStore()) return result;

    try {
        const placeholders = messageIds.map(() => "?").join(",");
        // Unary + excludes the session index from planning. The requested
        // primary keys, not the size of the session, must bound this lookup.
        const rows =
            getHarness() === "opencode2"
                ? (getReadOnlySessionDb("v2")
                      .prepare(
                          `SELECT id, COALESCE(time_created, json_extract(data, '$.time.created')) AS time_created
                             FROM session_message WHERE +session_id = ? AND id IN (${placeholders})`,
                      )
                      .all(sessionId, ...messageIds) as MessageTimeRow[])
                : withReadOnlySessionDb(
                      (db) =>
                          db
                              .prepare(
                                  `SELECT id, time_created FROM message WHERE +session_id = ? AND id IN (${placeholders})`,
                              )
                              .all(sessionId, ...messageIds) as MessageTimeRow[],
                  );
        for (const row of rows) {
            if (typeof row.id === "string" && typeof row.time_created === "number") {
                result.set(row.id, row.time_created);
            }
        }
    } catch (error) {
        logProbeFailureOnce(resolveOpenCodeDbPath(), error);
    }

    return result;
}

export function findLastAssistantModelFromOpenCodeDb(
    sessionId: string,
): { providerID: string; modelID: string; agent?: string } | null {
    if (!harnessOwnsOpenCodeStore()) return null;
    const resolution = resolveOpenCodeDbPath();
    try {
        if (!openCodeDbPathExists(resolution)) {
            throw new Error(`OpenCode session database is unavailable at ${resolution.path}`);
        }
        const db = new Database(resolution.path, { readonly: true });
        try {
            const queryV2 = (): (AssistantModelRow & { agent?: string | null }) | null =>
                db
                    .prepare(
                        `SELECT json_extract(data, '$.model.providerID') as providerID,
                                json_extract(data, '$.model.id') as modelID,
                                json_extract(data, '$.agent') as agent
                         FROM session_message
                         WHERE session_id = ?
                           AND type = 'assistant'
                           AND json_extract(data, '$.model.providerID') IS NOT NULL
                           AND json_extract(data, '$.model.id') IS NOT NULL
                         ORDER BY seq DESC
                         LIMIT 1`,
                    )
                    .get(sessionId) as (AssistantModelRow & { agent?: string | null }) | null;
            const queryV1 = (): (AssistantModelRow & { agent?: string | null }) | null =>
                db
                    .prepare(
                        `SELECT json_extract(data, '$.providerID') as providerID,
                                json_extract(data, '$.modelID') as modelID,
                                json_extract(data, '$.agent') as agent
                         FROM message
                         WHERE session_id = ?
                           AND json_extract(data, '$.role') = 'assistant'
                           AND json_extract(data, '$.providerID') IS NOT NULL
                           AND json_extract(data, '$.modelID') IS NOT NULL
                         ORDER BY time_created DESC
                         LIMIT 1`,
                    )
                    .get(sessionId) as (AssistantModelRow & { agent?: string | null }) | null;

            // Because OpenCode 1.18 also creates session_message, the table's
            // presence cannot identify the store generation. Use the shared guard
            // for both queries; it recognizes migrated v2 stores by session_v2.
            let row: (AssistantModelRow & { agent?: string | null }) | null = null;
            try {
                assertOpenCodeStoreGeneration(db, "v2", resolution.path);
                row = queryV2();
            } catch {
                // If this is v1 or does not match the expected v2 schema, try v1 next.
            }
            if (!row) {
                try {
                    assertOpenCodeStoreGeneration(db, "v1", resolution.path);
                    row = queryV1();
                } catch {
                    // The v1 guard rejects native v2 schemas, so no fallback applies.
                }
            }
            if (!row || typeof row.providerID !== "string" || typeof row.modelID !== "string") {
                return null;
            }
            const agent =
                typeof row.agent === "string" && row.agent.length > 0 ? row.agent : undefined;
            return {
                providerID: row.providerID,
                modelID: row.modelID,
                ...(agent ? { agent } : {}),
            };
        } finally {
            closeQuietly(db);
        }
    } catch (error) {
        logProbeFailureOnce(resolution, error);
        return null;
    }
}
