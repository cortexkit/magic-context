import { createHash, randomBytes } from "node:crypto";
import { existsSync, mkdirSync, renameSync, unlinkSync } from "node:fs";
import { basename, dirname, join, resolve } from "node:path";
import { getMagicContextStorageDir } from "@magic-context/core/shared/data-path";
import {
    resolveModelRefForOmp,
    resolveModelRefForPi,
} from "@magic-context/core/shared/harness-provider-map";
import {
    assertOpenCodeStoreGeneration,
    isOpenCodeV2Store,
} from "@magic-context/core/shared/opencode-db-path";
import type { Database as DatabaseType } from "@magic-context/core/shared/sqlite";
import { writeFileAtomic } from "../lib/atomic-write";
import { helpHint, renderHelp } from "../lib/cli-help";
import { commandTokens } from "../lib/cli-options";
import {
    getPersistedSchemaVersion,
    openExistingContextDatabase,
    openExistingContextDatabaseForMutation,
    openExistingDatabase,
} from "../lib/database-access";
import { getOpenCodeDatabasePath, projectPathToPiSessionSlug } from "../lib/migration-paths";
import {
    type SourceMessageRow as OpenCodeMessageRow,
    type SourcePartRow as OpenCodePartRow,
    type SourceSessionRow as OpenCodeSessionRow,
    readSourceChat,
    type SourceChat,
} from "../lib/opencode-chat";
import { getOmpSessionsRoot, getPiSessionsRoot } from "../lib/paths";
import { assertNoUnmigratedAuthority } from "../lib/single-store-safety";

export interface MigrateOpenCodeSessionToPiOptions {
    /**
     * OpenCode source DB handle, only read. A chat that OpenCode 2 holds is read
     * through a second connection, so its store must be a file. Owns nothing
     * about Magic Context state — that lives in the cortexkit DB below.
     */
    db?: DatabaseLike;
    /**
     * Magic Context shared-DB handle (`~/.local/share/cortexkit/magic-context/context.db`).
     * The migrator reads source compartments + facts under both OpenCode
     * labels keyed by source session_id and writes copies
     * keyed by the new session_id under the target harness. When omitted,
     * the migrator opens the canonical path read-write.
     *
     * Pass `null` explicitly to skip the cortexkit copy entirely (the
     * legacy V1 behavior — JSONL only).
     */
    cortexkitDb?: DatabaseLike | null;
    fs?: FileSystemLike;
    now?: Date;
    /** Supply candidate short IDs instead of drawing them from the system RNG. */
    drawEntryId?: () => string;
    sessionId: string;
    maxMessages?: number;
    dryRun?: boolean;
    opencodeDbPath?: string;
    cortexkitDbPath?: string;
    piSessionsRoot?: string;
    provider?: string;
    modelId?: string;
    /**
     * Target harness recorded in the migration journal key and on the copied
     * compartments and facts. Defaults to "pi"; pass "omp" when the session JSONL
     * is written into OMP's sessions root.
     */
    targetHarness?: "pi" | "omp";
}

export interface MigrationResult {
    recovered?: never;
    outputPath: string;
    piSessionId: string;
    messageCount: number;
    byteCount: number;
    /** Messages in the source chat, without the undone ones. */
    sourceMessageCount: number;
    /** Messages that the person had undone in OpenCode. They are left out. */
    undoneMessageCount: number;
    /** Number of OpenCode compartments copied to the new Pi session_id. */
    compartmentsCopied: number;
    /** Number of OpenCode session_facts copied to the new Pi session_id. */
    factsCopied: number;
    /** Number of the chat's own active notes copied to the new Pi session_id. */
    notesCopied: number;
    /** Number of compartment boundaries that were nearest-at-or-before remapped (vs exact match). */
    boundariesApproximated: number;
    compactionMarkerWritten: boolean;
    compactionBoundaryEntryId?: string;
    compactionFirstKeptEntryId?: string;
    /** Records the shared database's persisted schema version before and after migration so callers can verify it stays within the running plugin's supported limit. */
    cortexkitSchemaVersionBefore?: number;
    cortexkitSchemaVersionAfter?: number;
    /**
     * Journal key (hash of source session + target harness) when the shared-DB
     * crash-recovery journal tracked this migration. Absent for dry runs and
     * JSONL-only migrations without a cortexkit database.
     */
    migrationKey?: string;
    /** True when a journal row from an earlier interrupted attempt supplied the Pi session identity. */
    journalResumed?: boolean;
    /** Recovery sweep reconciled before this migration ran (only when the journal is active). */
    recovery?: MigrationSweepReport;
    dryRun: boolean;
}

interface RecoveredMigrationResult {
    recovered: "matches" | "differs" | "unverified";
    outputPath: string;
    piSessionId: string;
    recovery: MigrationSweepReport;
}

/**
 * One in-flight row of the `migration_pending` journal. Column names avoid a
 * bare `session_id` on purpose: the structural clearSession contract wipes
 * every table carrying that column, and session deletion must not destroy
 * crash-recovery records.
 */
export interface MigrationPendingRow {
    migration_key: string;
    source_session_id: string;
    target_harness: string;
    pi_session_id: string;
    final_path: string;
    stage_path: string;
    content_sha256: string;
    phase: "staged" | "db_committed";
    created_at: number;
}

/** Outcome of reconciling interrupted migrations by journal phase. */
export interface MigrationSweepReport {
    /** Finished migrations whose journal row outlived the final rename. */
    completed: number;
    /** db_committed rows roll-forwarded (stage file renamed to its final path). */
    rolledForward: number;
    /** staged rows rolled back (stage file removed; shared state provably absent). */
    rolledBack: number;
    /**
     * db_committed rows whose stage AND final files are both missing. The shared
     * state committed but the session bytes were lost; these are reported, never
     * silently deleted.
     */
    lost: MigrationPendingRow[];
}

export interface MigrateCliOptions {
    from?: string;
    to?: string;
    session?: string;
    maxMessages?: number;
    dryRun?: boolean;
}

type DatabaseLike = Pick<DatabaseType, "prepare" | "close" | "exec">;

type FileSystemLike = {
    writeFileAtomic(path: string, data: string): unknown;
    unlinkSync(path: string): unknown;
    existsSync(path: string): boolean;
    renameSync(from: string, to: string): unknown;
    mkdirSync(path: string, options?: { recursive?: boolean }): unknown;
};

type StatementLike<T = unknown> = {
    get(...params: unknown[]): T | undefined;
    all(...params: unknown[]): T[];
    run(...params: unknown[]): unknown;
};

type PiJson = Record<string, unknown>;

type OpenCodeMessageTokens = {
    input?: number;
    output?: number;
    reasoning?: number;
    total?: number;
    cache?: { read?: number; write?: number };
};

type OpenCodeMessageData = {
    role?: string;
    time?: { created?: number };
    modelID?: string;
    providerID?: string;
    model?: { providerID?: string; modelID?: string };
    tokens?: OpenCodeMessageTokens;
};

type OpenCodePartData = {
    type?: string;
    text?: string;
    /** Shown to the person but never sent to the model, such as a Magic Context notice. */
    ignored?: boolean;
    filename?: string;
    name?: string;
    tool?: string;
    tool_name?: string;
    callID?: string;
    call_id?: string;
    toolCallId?: string;
    tool_call_id?: string;
    input?: unknown;
    output?: unknown;
    state?: {
        status?: string;
        input?: unknown;
        output?: unknown;
        /** The text of a failed tool. OpenCode sets no output then. */
        error?: unknown;
        title?: string;
        metadata?: { output?: unknown };
    };
    metadata?: { anthropic?: { signature?: string } };
};

interface CortexkitCompartmentRow {
    sequence: number;
    start_message: number;
    end_message: number;
    start_message_id: string;
    end_message_id: string;
    title: string;
    content: string;
    created_at: number;
    p1: string | null;
    p2: string | null;
    p3: string | null;
    p4: string | null;
    importance: number | null;
    episode_type: string | null;
    legacy: number;
}

interface CortexkitSessionFactRow {
    category: string;
    content: string;
    created_at: number;
    updated_at: number;
}

interface CortexkitNoteRow {
    content: string;
    created_at: number;
    updated_at: number;
    /** The number of the message that was the newest one when the note was written. */
    anchor_ordinal: number | null;
}

const DEFAULT_PROVIDER = "openai-codex";
const DEFAULT_MODEL = "gpt-5.5";
const MIGRATION_COMPACTION_SUMMARY =
    "Magic Context compacted prior conversation. See <session-history> block for the structured summary.";
/**
 * Directory name for staged migration JSONL, created as a SIBLING of the
 * target sessions root (e.g. `~/.pi/agent/.mc-migrations` for the default Pi
 * layout). Staging outside the sessions tree keeps half-written migrations
 * away from any harness that scans session files by suffix, while staying on
 * the same filesystem so the stage→final rename remains atomic.
 */
const MIGRATION_STAGE_DIRNAME = ".mc-migrations";

function defaultOpenCodeDbPath(): string {
    return getOpenCodeDatabasePath();
}

function defaultCortexkitDbPath(): string {
    return join(getMagicContextStorageDir(), "context.db");
}

function defaultPiSessionsRoot(): string {
    return getPiSessionsRoot();
}

function defaultFs(): FileSystemLike {
    return { writeFileAtomic, unlinkSync, existsSync, renameSync, mkdirSync };
}

function stmt<T>(db: DatabaseLike, sql: string): StatementLike<T> {
    return db.prepare(sql) as unknown as StatementLike<T>;
}

export function projectPathToPiDirSlug(
    projectPath: string,
    platform: NodeJS.Platform = process.platform,
): string {
    return projectPathToPiSessionSlug(projectPath, platform);
}

export function formatPiFilenameTimestamp(date: Date): string {
    return date.toISOString().replaceAll(":", "-").replace(".", "-");
}

export function generateUuidV7(date = new Date()): string {
    const bytes = randomBytes(16);
    let ms = BigInt(date.getTime());
    for (let i = 5; i >= 0; i--) {
        bytes[i] = Number(ms & 0xffn);
        ms >>= 8n;
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x70;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    const hex = bytes.toString("hex");
    return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

function shortId(): string {
    return randomBytes(4).toString("hex");
}

/**
 * Stable identity for one (source session, target harness) migration. Hashed
 * so the journal's PRIMARY KEY is fixed-size and filesystem-neutral; identical
 * across retries, which is what lets a re-run resume the original attempt's
 * Pi session identity instead of minting a second one.
 */
export function migrationKeyFor(sourceSessionId: string, targetHarness: string): string {
    return createHash("sha256").update(`${sourceSessionId}\n${targetHarness}`).digest("hex");
}

function hasTable(db: DatabaseLike, name: string): boolean {
    return Boolean(
        stmt(db, "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?").get(name),
    );
}

function hasMigrationJournal(db: DatabaseLike): boolean {
    return hasTable(db, "migration_pending");
}

/**
 * Reconcile interrupted migrations recorded in `migration_pending`, by phase
 * and with NO time thresholds — a row is only ever reconciled by what its
 * phase and files prove:
 *
 *   final file present            → done (crash between rename and row
 *                                    deletion): delete the row.
 *   phase=db_committed + stage    → ROLL FORWARD: the shared-DB state
 *                                    committed, so finish the rename and
 *                                    delete the row.
 *   phase=staged                  → ROLL BACK: delete stage file + row. The
 *                                    shared-DB state is provably absent
 *                                    because the phase only advances inside
 *                                    the same transaction that writes it.
 *   phase=db_committed, no files  → the staged bytes were lost after the DB
 *                                    commit. Report loudly and keep the row —
 *                                    the checksum names what was lost; never
 *                                    silently delete.
 *
 * Idempotent: running it against an already-clean journal is a no-op.
 */
export function sweepPendingMigrations(
    db: DatabaseLike,
    fs: FileSystemLike = defaultFs(),
    onFinished?: (row: MigrationPendingRow) => void,
): MigrationSweepReport {
    const report: MigrationSweepReport = {
        completed: 0,
        rolledForward: 0,
        rolledBack: 0,
        lost: [],
    };
    if (!hasMigrationJournal(db)) return report;

    const rows = stmt<MigrationPendingRow>(
        db,
        `SELECT migration_key, source_session_id, target_harness, pi_session_id,
               final_path, stage_path, content_sha256, phase, created_at
          FROM migration_pending
      ORDER BY created_at ASC`,
    ).all();

    for (const row of rows) {
        if (fs.existsSync(row.final_path)) {
            // Finished: the rename landed but the journal row deletion didn't.
            stmt(db, "DELETE FROM migration_pending WHERE migration_key = ?").run(
                row.migration_key,
            );
            report.completed += 1;
            onFinished?.(row);
            continue;
        }
        if (row.phase === "db_committed") {
            if (fs.existsSync(row.stage_path)) {
                // Roll forward: shared state is committed; complete the rename.
                fs.mkdirSync(dirname(row.final_path), { recursive: true });
                fs.renameSync(row.stage_path, row.final_path);
                stmt(db, "DELETE FROM migration_pending WHERE migration_key = ?").run(
                    row.migration_key,
                );
                report.rolledForward += 1;
                onFinished?.(row);
            } else {
                // Lost: committed state with no recoverable session bytes.
                report.lost.push(row);
            }
            continue;
        }
        // phase === "staged": roll back. Best-effort stage removal — a missing
        // stage file is fine (the row still goes away).
        try {
            fs.unlinkSync(row.stage_path);
        } catch {
            // The staged file may already be gone; the row deletion below is
            // the authoritative rollback.
        }
        stmt(db, "DELETE FROM migration_pending WHERE migration_key = ?").run(row.migration_key);
        report.rolledBack += 1;
    }
    return report;
}

const JOURNAL_SELECT_SQL = `SELECT migration_key, source_session_id, target_harness, pi_session_id,
               final_path, stage_path, content_sha256, phase, created_at
          FROM migration_pending WHERE migration_key = ?`;

function readPendingMigration(
    db: DatabaseLike,
    migrationKey: string,
): MigrationPendingRow | undefined {
    return stmt<MigrationPendingRow>(db, JOURNAL_SELECT_SQL).get(migrationKey);
}

function migrationRequestToken(
    options: readonly unknown[],
    chat: SourceChat,
    state: SourceMigrationState,
): string {
    const hash = createHash("sha256");
    const add = (value: unknown) => hash.update(`${JSON.stringify(value)}\n`);
    add(options);
    add(chat.session);
    add([chat.sourceMessageCount, chat.undoneMessageCount, [...chat.undoneMessageIds]]);
    // Hash each row separately so a large chat does not need a second serialized copy.
    for (const rows of [chat.messages, chat.parts, state.compartments, state.facts, state.notes]) {
        add(rows.length);
        for (const row of rows) add(row);
    }
    return `v1-${hash.digest("hex").slice(0, 32)}`;
}

function requestTokenFromStage(path: string): string | undefined {
    return /^(v1-[0-9a-f]{32})(?:-[0-9a-f]+)?\.jsonl$/.exec(basename(path))?.[1];
}

function newStagePath(directory: string, requestToken: string): string {
    return join(directory, `${requestToken}-${randomBytes(8).toString("hex")}.jsonl`);
}

/**
 * Claim the journal identity for this migration key BEFORE building the
 * session content: mint the Pi uuid on first attempt and persist it in a
 * phase=staged row, or reuse the persisted row on retry. The content embeds
 * the identity (session entry + filename), so the identity must be settled
 * first — and a re-run must never mint a second identity for the same pending key.
 *
 * The checksum is still unknown at claim time (the bytes are built after);
 * the row lands with an empty placeholder and `commitStagedChecksum` fills it
 * once the content exists, before the stage file is written. A crash in that
 * window leaves a plain staged row, which the sweep rolls back safely.
 *
 * The insert is upsert-shaped (ON CONFLICT DO NOTHING + re-read) so a caller
 * can distinguish a new claim from a row another migration already owns.
 */
function claimJournalIdentity(args: {
    db: DatabaseLike;
    migrationKey: string;
    sourceSessionId: string;
    targetHarness: string;
    finalPathFor: (piSessionId: string) => string;
    stageDir: string;
    requestToken: string;
    now: number;
}): { row: MigrationPendingRow; resumed: boolean } {
    const existing = readPendingMigration(args.db, args.migrationKey);
    if (existing) {
        return { row: existing, resumed: true };
    }

    const piSessionId = generateUuidV7(new Date(args.now));
    stmt(
        args.db,
        `INSERT INTO migration_pending (
             migration_key, source_session_id, target_harness, pi_session_id,
             final_path, stage_path, content_sha256, phase, created_at
         ) VALUES (?, ?, ?, ?, ?, ?, '', 'staged', ?)
         ON CONFLICT(migration_key) DO NOTHING`,
    ).run(
        args.migrationKey,
        args.sourceSessionId,
        args.targetHarness,
        piSessionId,
        args.finalPathFor(piSessionId),
        newStagePath(args.stageDir, args.requestToken),
        args.now,
    );
    // Re-read: a concurrent writer may have won the insert race.
    const row = readPendingMigration(args.db, args.migrationKey);
    if (!row) {
        throw new Error("migration journal row disappeared during insert; aborting migration");
    }
    return { row, resumed: row.pi_session_id !== piSessionId };
}

/**
 * Complete a new claim, before writing the stage. A replacement for a lost
 * committed stage must instead leave the entire old journal row intact until
 * the shared-state transaction is ready to commit the new pair.
 */
function commitStagedChecksum(
    db: DatabaseLike,
    row: MigrationPendingRow,
    checksum: string,
): MigrationPendingRow {
    const updated = stmt(
        db,
        `UPDATE migration_pending SET content_sha256 = ?
        WHERE migration_key = ? AND pi_session_id = ? AND phase = 'staged' AND stage_path = ?`,
    ).run(checksum, row.migration_key, row.pi_session_id, row.stage_path) as {
        changes?: number | bigint;
    };
    ensureJournalRowUpdated(updated);
    return { ...row, content_sha256: checksum };
}

function ensureJournalRowUpdated(updated: { changes?: number | bigint }): void {
    if (Number(updated.changes ?? 0) !== 1) {
        throw new Error(
            "The migration journal row changed in another process; nothing was committed. Re-run doctor migrate for this session.",
        );
    }
}

function parseJsonObject<T>(text: string): T {
    const parsed = JSON.parse(text);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
        throw new Error("Expected JSON object");
    }
    return parsed as T;
}

function isoFromMs(ms: number | undefined, fallback: Date): string {
    return new Date(
        typeof ms === "number" && Number.isFinite(ms) ? ms : fallback.getTime(),
    ).toISOString();
}

function textFromUnknown(value: unknown): string {
    if (value === undefined || value === null) return "";
    if (typeof value === "string") return value;
    return JSON.stringify(value, null, 2);
}

function roleFromMessage(row: OpenCodeMessageRow): "user" | "assistant" | undefined {
    const data = parseJsonObject<OpenCodeMessageData>(row.data);
    // The answer that Magic Context adds to its compaction mark is for OpenCode alone.
    // In the copy it would be a sentence that the model never said.
    if (data.providerID === "magic-context") return undefined;
    return data.role === "user" || data.role === "assistant" ? data.role : undefined;
}

function tokensFromMessage(row: OpenCodeMessageRow): OpenCodeMessageTokens {
    try {
        const data = parseJsonObject<OpenCodeMessageData>(row.data);
        return data.tokens ?? {};
    } catch {
        return {};
    }
}

/** A model as Pi and Oh My Pi name it. */
interface PiModel {
    provider: string;
    modelId: string;
}

/** The message's model under the target's name for its provider. */
function modelFromMessage(
    row: OpenCodeMessageRow,
    targetHarness: "pi" | "omp",
): PiModel | undefined {
    let data: OpenCodeMessageData;
    try {
        data = parseJsonObject<OpenCodeMessageData>(row.data);
    } catch {
        // Ignore malformed rows; conversion will surface concrete row errors.
        return undefined;
    }
    const provider = data.providerID ?? data.model?.providerID;
    const modelId = data.modelID ?? data.model?.modelID;
    // Magic Context names itself as the model of the marks it puts into a chat.
    if (!provider || !modelId || provider === "magic-context") return undefined;
    const ref = `${provider}/${modelId}`;
    const translated =
        targetHarness === "omp" ? resolveModelRefForOmp(ref) : resolveModelRefForPi(ref);
    const slash = translated.indexOf("/");
    return { provider: translated.slice(0, slash), modelId: translated.slice(slash + 1) };
}

/** The model that the chat used last. */
function newestModel(rows: readonly OpenCodeMessageRow[], targetHarness: "pi" | "omp"): PiModel {
    for (let index = rows.length - 1; index >= 0; index--) {
        const model = modelFromMessage(rows[index] as OpenCodeMessageRow, targetHarness);
        if (model) return model;
    }
    return { provider: DEFAULT_PROVIDER, modelId: DEFAULT_MODEL };
}

function sourceToolCallId(part: OpenCodePartData): string | undefined {
    return part.callID ?? part.call_id ?? part.toolCallId ?? part.tool_call_id;
}

type AllocateEntryId = (prefix?: string) => string;

function normalizeOpenCodeTool(
    part: OpenCodePartData,
    allocateId: AllocateEntryId,
): {
    callId: string;
    name: string;
    input: unknown;
    output: unknown;
    isError: boolean;
} {
    const callId = sourceToolCallId(part) ?? allocateId("migrated_");
    const name = part.tool ?? part.tool_name ?? part.name ?? part.state?.title ?? "unknown_tool";
    const input = part.input ?? part.state?.input ?? {};
    const output = part.output ?? part.state?.output ?? part.state?.metadata?.output ?? "";
    if (part.state?.status !== "error") return { callId, name, input, output, isError: false };
    // A tool that was interrupted can have written some output before the error.
    const text = [textFromUnknown(output), textFromUnknown(part.state.error)]
        .filter((value) => value.length > 0)
        .join("\n\n");
    return { callId, name, input, output: text, isError: true };
}

/**
 * Build a Pi-shaped `usage` object from OpenCode `message.tokens`.
 *
 * OpenCode shape: `{ total, input, output, reasoning, cache: { read, write } }`.
 * Pi shape: `{ input, output, cacheRead, cacheWrite, totalTokens, cost: {...} }`.
 *
 * Pi's interactive footer reads `entry.message.usage.input` on every
 * assistant render. Without realistic numbers, `getContextUsage()` reports
 * 0% of the model's window because Pi sums these per-turn input fields.
 * Real numbers from the source session let the scheduler + historian
 * trigger correctly the moment a migrated session loads.
 *
 * Cost is set to zeroes — recovering OpenCode pricing is non-trivial and
 * Pi's footer aggregator handles missing cost gracefully.
 */
function tokensToPiUsage(tokens: OpenCodeMessageTokens | undefined): Record<string, unknown> {
    const input = tokens?.input ?? 0;
    const output = tokens?.output ?? 0;
    const cacheRead = tokens?.cache?.read ?? 0;
    const cacheWrite = tokens?.cache?.write ?? 0;
    const total = tokens?.total ?? input + output + cacheRead + cacheWrite;
    return {
        input,
        output,
        cacheRead,
        cacheWrite,
        totalTokens: total,
        cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
    };
}

/**
 * What every assistant message names besides its content. Pi and Oh My Pi take the
 * model of a chat from its newest answer when they open it.
 *
 * `api` is left out because OpenCode doesn't store it. Without it neither host takes
 * the answer for one of the model in use, which keeps them from replaying the
 * reasoning as signed: its signatures are not copied.
 */
interface AnswerSource {
    provider: string;
    model: string;
    usage: Record<string, unknown>;
}

function makeMessageEntry(
    id: string,
    role: "user" | "assistant",
    text: string,
    timestamp: string,
    parentId: string | null,
    source?: AnswerSource,
): PiJson {
    const message: Record<string, unknown> = {
        role,
        content: [{ type: "text", text }],
        timestamp: Date.parse(timestamp),
        ...(role === "assistant" ? source : {}),
    };
    return {
        type: "message",
        id,
        parentId,
        timestamp,
        message,
    };
}

function makeThinkingEntry(
    id: string,
    text: string,
    timestamp: string,
    parentId: string | null,
    source: AnswerSource,
): PiJson {
    return {
        type: "message",
        id,
        parentId,
        timestamp,
        message: {
            role: "assistant",
            content: [{ type: "thinking", thinking: text, thinkingSignature: null }],
            timestamp: Date.parse(timestamp),
            ...source,
        },
    };
}

function makeToolCallEntry(
    id: string,
    tool: { callId: string; name: string; input: unknown },
    timestamp: string,
    parentId: string | null,
    source: AnswerSource,
): PiJson {
    return {
        type: "message",
        id,
        parentId,
        timestamp,
        message: {
            role: "assistant",
            content: [
                {
                    type: "toolCall",
                    id: tool.callId,
                    name: tool.name,
                    arguments: tool.input ?? {},
                },
            ],
            timestamp: Date.parse(timestamp),
            ...source,
        },
    };
}

function makeToolResultEntry(
    id: string,
    tool: { callId: string; name: string; output: unknown; isError: boolean },
    timestamp: string,
    parentId: string | null,
): PiJson {
    return {
        type: "message",
        id,
        parentId,
        timestamp,
        message: {
            role: "toolResult",
            toolCallId: tool.callId,
            toolName: tool.name,
            content: [{ type: "text", text: textFromUnknown(tool.output) }],
            isError: tool.isError,
            timestamp: Date.parse(timestamp),
        },
    };
}

interface ConvertPartContext {
    role: "user" | "assistant";
    part: OpenCodePartData;
    allocateId: AllocateEntryId;
    timestamp: string;
    parentId: string | null;
    source: AnswerSource;
}

function convertPartToEntries(ctx: ConvertPartContext): PiJson[] {
    const { part, allocateId } = ctx;
    switch (part.type) {
        case "step-start":
        case "step-finish":
        case "patch":
            return [];
        case "text":
            // Pi has no such mark. As an ordinary message, the notice would reach the
            // model as if the person had written it.
            if (part.ignored === true) return [];
            return part.text
                ? [
                      makeMessageEntry(
                          allocateId(),
                          ctx.role,
                          part.text,
                          ctx.timestamp,
                          ctx.parentId,
                          ctx.source,
                      ),
                  ]
                : [];
        case "reasoning":
            return part.text
                ? [
                      makeThinkingEntry(
                          allocateId(),
                          part.text,
                          ctx.timestamp,
                          ctx.parentId,
                          ctx.source,
                      ),
                  ]
                : [];
        case "tool": {
            const tool = normalizeOpenCodeTool(part, allocateId);
            const call = makeToolCallEntry(
                allocateId(),
                tool,
                ctx.timestamp,
                ctx.parentId,
                ctx.source,
            );
            const result = makeToolResultEntry(
                allocateId(),
                tool,
                ctx.timestamp,
                call.id as string,
            );
            return [call, result];
        }
        case "file": {
            const name = part.filename ?? part.name ?? "attachment";
            return [
                makeMessageEntry(
                    allocateId(),
                    ctx.role,
                    `<file omitted: ${name}>`,
                    ctx.timestamp,
                    ctx.parentId,
                    ctx.source,
                ),
            ];
        }
        default:
            return [];
    }
}

interface BuildEntriesResult {
    entries: PiJson[];
    allocateId: AllocateEntryId;
    piSessionId: string;
    /**
     * Map from OpenCode message_id → the FIRST Pi entry id derived from that
     * source message. Compartment START boundaries remap through this map so a
     * source message that expands into several Pi entries keeps its whole
     * expansion inside the compartment (a last-entry-only remap would silently
     * shrink the start span).
     */
    messageIdToFirstPiEntryId: Map<string, string>;
    /**
     * Map from OpenCode message_id → the LAST Pi entry id derived from
     * that source message. Compartment END boundaries remap through this map
     * (it captures all parts of that source message).
     */
    messageIdToLastPiEntryId: Map<string, string>;
}

function buildPiEntries(params: {
    session: OpenCodeSessionRow;
    messages: OpenCodeMessageRow[];
    parts: OpenCodePartRow[];
    now: Date;
    provider: string;
    modelId: string;
    targetHarness: "pi" | "omp";
    drawEntryId: () => string;
    /**
     * The Pi session identity for the migrated JSONL. Minted by the caller (or
     * reused from the migration journal on retry) rather than here, so the
     * journal's persisted identity stays authoritative across attempts.
     */
    piSessionId: string;
}): BuildEntriesResult {
    const sessionUuid = params.piSessionId;
    const nowIso = params.now.toISOString();
    const takenIds = new Set([sessionUuid, params.session.id]);
    for (const message of params.messages) takenIds.add(message.id);
    const partsByMessage = new Map<string, OpenCodePartData[]>();
    for (const row of params.parts) {
        const part = parseJsonObject<OpenCodePartData>(row.data);
        takenIds.add(row.id);
        // A later tool can bring its own ID, so reserve it before drawing any IDs.
        const callId = part.type === "tool" ? sourceToolCallId(part) : undefined;
        if (callId !== undefined) takenIds.add(callId);
        const list = partsByMessage.get(row.message_id) ?? [];
        list.push(part);
        partsByMessage.set(row.message_id, list);
    }
    const allocateId: AllocateEntryId = (prefix = "") => {
        let id: string;
        do id = prefix + params.drawEntryId();
        while (takenIds.has(id));
        takenIds.add(id);
        return id;
    };
    const modelChangeId = allocateId();
    const entries: PiJson[] = [
        {
            type: "session",
            version: 3,
            id: sessionUuid,
            timestamp: nowIso,
            cwd: params.session.directory ?? params.session.path ?? process.cwd(),
        },
        {
            type: "model_change",
            id: modelChangeId,
            parentId: null,
            timestamp: nowIso,
            provider: params.provider,
            modelId: params.modelId,
            // Oh My Pi reads the model from this field and doesn't know the two above.
            ...(params.targetHarness === "omp"
                ? { model: `${params.provider}/${params.modelId}` }
                : {}),
        },
    ];

    // Migration boundary marker — appears as the first user message in
    // the migrated session. Its parent is the model change: both hosts read only
    // the entries on the way from the newest one back to the first.
    const boundary = makeMessageEntry(
        allocateId(),
        "user",
        `<!-- migrated from OpenCode session ${params.session.id} at ${nowIso} -->\n\nThe following conversation was migrated from a different harness. Reasoning context from prior turns may be incomplete; tool calls reference tools that may not exist in this environment.`,
        nowIso,
        modelChangeId,
    );
    entries.push(boundary);

    const messageIdToFirstPiEntryId = new Map<string, string>();
    const messageIdToLastPiEntryId = new Map<string, string>();

    let parentId = boundary.id as string;
    let model: PiModel = { provider: params.provider, modelId: params.modelId };
    for (const message of params.messages) {
        const role = roleFromMessage(message);
        if (!role) continue;
        const timestamp = isoFromMs(message.time_created, params.now);
        const tokens = tokensFromMessage(message);
        // An answer that names no model gets the one of the messages before it.
        model = modelFromMessage(message, params.targetHarness) ?? model;
        const source: AnswerSource = {
            provider: model.provider,
            model: model.modelId,
            usage: tokensToPiUsage(tokens),
        };

        let firstEntryIdForMessage: string | null = null;
        let lastEntryIdForMessage: string | null = null;
        for (const part of partsByMessage.get(message.id) ?? []) {
            const newEntries = convertPartToEntries({
                role,
                part,
                allocateId,
                timestamp,
                parentId,
                source,
            });
            for (const entry of newEntries) {
                if (entry.parentId === undefined || entry.parentId === parentId)
                    entry.parentId = parentId;
                entries.push(entry);
                parentId = entry.id as string;
                if (firstEntryIdForMessage === null) firstEntryIdForMessage = parentId;
                lastEntryIdForMessage = parentId;
            }
        }
        if (lastEntryIdForMessage !== null && firstEntryIdForMessage !== null) {
            messageIdToFirstPiEntryId.set(message.id, firstEntryIdForMessage);
            messageIdToLastPiEntryId.set(message.id, lastEntryIdForMessage);
        }
    }

    return {
        entries,
        allocateId,
        piSessionId: sessionUuid,
        messageIdToFirstPiEntryId,
        messageIdToLastPiEntryId,
    };
}

export function assertMigrationParentChain(entries: readonly PiJson[]): void {
    // The session header is not a branch entry. Everything after it must be
    // reachable exactly once from the leaf, or the host can silently lose history.
    const parents = new Map<string, string | null>();
    for (let index = 1; index < entries.length; index++) {
        const { id, parentId } = entries[index];
        if (typeof id !== "string" || !id || (parentId !== null && typeof parentId !== "string")) {
            throw new Error(
                "Cannot publish the migrated session: an entry has an invalid ID or parent ID.",
            );
        }
        if (parents.has(id)) {
            throw new Error(`Cannot publish the migrated session: duplicate entry ID ${id}.`);
        }
        parents.set(id, parentId);
    }
    const visited = new Set<string>();
    let id = entries.at(-1)?.id as string | null | undefined;
    while (id !== null) {
        if (id === undefined) {
            throw new Error(
                "Cannot publish the migrated session: the branch has a missing parent or leaf.",
            );
        }
        if (visited.has(id)) {
            throw new Error(
                `Cannot publish the migrated session: the parent chain loops at entry ${id}.`,
            );
        }
        visited.add(id);
        id = parents.get(id);
    }
    if (visited.size !== parents.size) {
        throw new Error(
            "Cannot publish the migrated session: the leaf does not reach every entry.",
        );
    }
}

function fetchRows(
    db: DatabaseLike,
    sessionId: string,
    maxMessages: number | undefined,
): SourceChat {
    db.exec("PRAGMA busy_timeout=5000");
    db.exec("BEGIN DEFERRED");
    try {
        const chat = readSourceChat(db, sessionId, maxMessages);
        db.exec("COMMIT");
        return chat;
    } catch (error) {
        try {
            db.exec("ROLLBACK");
        } catch {
            // Preserve the read failure if the transaction already closed.
        }
        throw error;
    }
}

/** The migrated source messages and the Pi entries made from them. */
interface SourceMessageMap {
    /** Every migrated message in chat order, also those without an entry. */
    messageIds: readonly string[];
    /** The index of each id in `messageIds`. */
    positions: ReadonlyMap<string, number>;
    firstPiEntryId: ReadonlyMap<string, string>;
    lastPiEntryId: ReadonlyMap<string, string>;
}

/**
 * Translate an OpenCode boundary id to the equivalent Pi entry id.
 *
 * Strategy (in order):
 *   1. If the OpenCode message id maps directly to a Pi entry, use that.
 *      The EDGE selects which derived entry: a START boundary maps to the
 *      FIRST Pi entry derived from the source message and an END boundary to
 *      the LAST, so a source message that expands into several Pi entries
 *      stays fully inside the compartment on both sides.
 *      A START message without an entry of its own is handled before this:
 *      see remapEmptyStart.
 *   2. Otherwise find the nearest earlier source message that has an entry and
 *      use ITS LAST Pi entry — the closest point still before the missing
 *      boundary, for start and end edges alike.
 *   3. If there is none, or the id isn't among the migrated messages and so
 *      lies before them, return undefined and the caller drops the compartment.
 *
 * "Earlier" is a position in `source.messageIds`, never a comparison of the ids.
 * The time in an OpenCode id has 48 bits and starts again at zero every 2.2 years,
 * last on 2026-08-14, so a newer message can have the smaller id.
 *
 * Returns `{ piEntryId, exact }` so the caller can count approximations.
 */
function remapBoundaryId(
    openCodeMessageId: string,
    edge: "start" | "end",
    source: SourceMessageMap,
): { piEntryId: string; exact: boolean } | undefined {
    const directMap = edge === "start" ? source.firstPiEntryId : source.lastPiEntryId;
    const direct = directMap.get(openCodeMessageId);
    if (direct !== undefined) return { piEntryId: direct, exact: true };

    const position = source.positions.get(openCodeMessageId) ?? 0;
    for (let index = position - 1; index >= 0; index--) {
        const piEntryId = source.lastPiEntryId.get(source.messageIds[index] as string);
        if (piEntryId !== undefined) return { piEntryId, exact: false };
    }
    return undefined;
}

/**
 * A compartment can start with a message that has no Pi entry, such as a hidden
 * notice after the previous turn. Its history then starts at the next message that
 * has one. The nearest earlier entry belongs to the compartment before it, and at
 * the start of a chat there is none, which would drop the first compartment.
 *
 * Returns undefined when the compartment starts before the migrated messages or
 * has no message with an entry.
 */
function remapEmptyStart(
    startMessageId: string,
    endMessageId: string,
    source: SourceMessageMap,
): { piEntryId: string; exact: boolean } | undefined {
    if (source.firstPiEntryId.has(startMessageId)) return undefined;
    const start = source.positions.get(startMessageId);
    const end = source.positions.get(endMessageId);
    if (start === undefined || end === undefined) return undefined;
    for (let index = start + 1; index <= end; index++) {
        const piEntryId = source.firstPiEntryId.get(source.messageIds[index] as string);
        if (piEntryId !== undefined) return { piEntryId, exact: false };
    }
    return undefined;
}

interface CopyMagicContextStateResult {
    factsCopied: number;
    notesCopied: number;
    boundariesApproximated: number;
    lastCompartmentEndPiEntryId?: string;
}

interface RemappedCompartment {
    sequence: number;
    start_message: number;
    end_message: number;
    start_message_id: string;
    end_message_id: string;
    title: string;
    content: string;
    p1: string | null;
    p2: string | null;
    p3: string | null;
    p4: string | null;
    importance: number | null;
    episode_type: string | null;
    legacy: number;
}

/** A note of the source chat, with the Pi entry that was the newest when it was written. */
interface RemappedNote extends CortexkitNoteRow {
    anchorEntryId: string | undefined;
}

/**
 * The remapped state to copy, plus a committer that performs all writes
 * inside a single transaction. The plan is computed without writing so the
 * caller can (a) read `lastCompartmentEndPiEntryId` for the compaction marker,
 * (b) derive runtime-basis ordinals into `remappedCompartments` AFTER the
 * compaction marker mutates the entry array, and (c) write the Pi JSONL file
 * FIRST, then call `commit()` only after the file persists — so an
 * interruption never leaves orphaned shared-DB rows with no usable session
 * file.
 *
 * The journal update and state writes commit together, so the sweep only
 * publishes a file with the same entry IDs that the database records as the
 * start and end of each copied summary.
 */
interface CopyMagicContextStatePlan extends CopyMagicContextStateResult {
    /**
     * Remapped rows awaiting runtime-basis ordinals (start_message /
     * end_message) before commit. Exposed so the caller derives them from the
     * FINAL entry array (post compaction-marker insertion). That step removes
     * the rows whose messages didn't come along.
     */
    remappedCompartments: RemappedCompartment[];
    /** Notes awaiting `anchor_ordinal` in the same way. */
    remappedNotes: RemappedNote[];
    commit: (journal: {
        previous: MigrationPendingRow;
        stagePath: string;
        checksum: string;
    }) => void;
}

interface CompactionMarkerResult {
    written: boolean;
    boundaryEntryId?: string;
    firstKeptEntryId?: string;
}

function insertCompactionMarker(
    entries: PiJson[],
    boundaryEntryId: string | undefined,
    allocateId: AllocateEntryId,
): CompactionMarkerResult {
    if (boundaryEntryId === undefined) return { written: false };

    const boundaryIndex = entries.findIndex((entry) => entry.id === boundaryEntryId);
    if (boundaryIndex < 0) return { written: false };

    const firstKept = entries[boundaryIndex + 1];
    if (!firstKept?.id) return { written: false };

    const compactedPrefixChars = entries
        .slice(0, boundaryIndex + 1)
        .reduce((total, entry) => total + JSON.stringify(entry.message ?? "").length, 0);
    const compactionId = allocateId();
    const marker: PiJson = {
        type: "compaction",
        id: compactionId,
        parentId: boundaryEntryId,
        timestamp: String(entries[boundaryIndex].timestamp),
        summary: MIGRATION_COMPACTION_SUMMARY,
        firstKeptEntryId: firstKept.id,
        tokensBefore: Math.ceil(compactedPrefixChars / 4),
        fromHook: true,
    };

    firstKept.parentId = compactionId;
    entries.splice(boundaryIndex + 1, 0, marker);
    return {
        written: true,
        boundaryEntryId,
        firstKeptEntryId: firstKept.id as string,
    };
}

interface SourceMigrationState {
    compartments: CortexkitCompartmentRow[];
    facts: CortexkitSessionFactRow[];
    notes: CortexkitNoteRow[];
    hasNotes: boolean;
}

function readSourceMigrationState(db: DatabaseLike, sessionId: string): SourceMigrationState {
    // A chat that went on in OpenCode 2 has older rows under `opencode` and
    // newer ones under `opencode2`. One sequence counts through both.
    const compartments = stmt<CortexkitCompartmentRow>(
        db,
        `SELECT sequence, start_message, end_message, start_message_id, end_message_id,
                title, content, created_at, p1, p2, p3, p4, importance, episode_type, legacy
           FROM compartments
          WHERE session_id = ? AND harness IN ('opencode', 'opencode2')
       ORDER BY sequence ASC`,
    ).all(sessionId);
    const facts = stmt<CortexkitSessionFactRow>(
        db,
        `SELECT category, content, created_at, updated_at
           FROM session_facts
          WHERE session_id = ? AND harness IN ('opencode', 'opencode2')
       ORDER BY category ASC, id ASC`,
    ).all(sessionId);
    // Smart notes belong to the project, so the new chat sees them without a copy.
    const hasNotes = hasTable(db, "notes");
    const notes = hasNotes
        ? stmt<CortexkitNoteRow>(
              db,
              `SELECT content, created_at, updated_at, anchor_ordinal
           FROM notes
          WHERE session_id = ? AND type = 'session' AND status = 'active'
       ORDER BY id ASC`,
          ).all(sessionId)
        : [];
    return { compartments, facts, notes, hasNotes };
}

/**
 * Copy compartments, session_facts and the chat's own active notes from the
 * source OpenCode session into a new Pi session keyed by the migrated session UUID. Boundary
 * IDs are remapped from OpenCode message ids to Pi entry ids (the
 * runtime path also stores entry.id; see read-session-pi.ts and
 * inject-compartments-pi.ts for the consumer).
 *
 * The shared cortexkit DB is treated as already-initialized (Magic
 * Context creates it on first plugin load). We only INSERT here —
 * never CREATE TABLE — because the schema migration system owns that
 * lifecycle.
 *
 * On dry runs we still read source state and compute the remap so the
 * result counts are accurate, but we don't write anything to the DB.
 */
function copyMagicContextState(args: {
    cortexkitDb: DatabaseLike;
    sourceState: SourceMigrationState;
    piSessionId: string;
    /** The label the target registers its sessions under. Search by meaning matches on it. */
    targetHarness: "pi" | "omp";
    messageIdToFirstPiEntryId: Map<string, string>;
    messageIdToLastPiEntryId: Map<string, string>;
    /** Every migrated source message in chat order, also those without an entry. */
    sourceMessages: readonly OpenCodeMessageRow[];
    /** Messages that the person undid. A summary that tells of one is left out. */
    undoneMessageIds: ReadonlySet<string>;
    now: number;
    dryRun: boolean;
}): CopyMagicContextStatePlan {
    const {
        compartments: sourceCompartments,
        facts,
        notes: sourceNotes,
        hasNotes,
    } = args.sourceState;

    const tellsOfUndone = (c: CortexkitCompartmentRow) =>
        args.undoneMessageIds.has(c.start_message_id) ||
        args.undoneMessageIds.has(c.end_message_id);
    const firstUndoneSummaryAt = Math.min(
        ...sourceCompartments.filter(tellsOfUndone).map((c) => c.created_at),
    );

    const seenFacts = new Set<string>();
    const sourceFacts = facts
        .filter((fact) => {
            // Both labels can hold the same fact.
            const key = JSON.stringify([fact.category, fact.content]);
            return !seenFacts.has(key) && Boolean(seenFacts.add(key));
        })
        // Facts name no message. They are stored in one go with the summaries, so
        // those as old as a summary of undone messages, or newer, can come from them.
        .filter((fact) => fact.created_at < firstUndoneSummaryAt);

    const source: SourceMessageMap = {
        messageIds: args.sourceMessages.map((message) => message.id),
        positions: new Map(args.sourceMessages.map((message, index) => [message.id, index])),
        firstPiEntryId: args.messageIdToFirstPiEntryId,
        lastPiEntryId: args.messageIdToLastPiEntryId,
    };
    let boundariesApproximated = 0;
    const remappedCompartments: RemappedCompartment[] = [];

    for (const c of sourceCompartments) {
        if (tellsOfUndone(c)) continue;
        // A start that is there proves that a missing end isn't older than the
        // migrated messages: that message was deleted. Ending the summary where it
        // starts keeps it, and leaves the messages after it visible.
        const endMessageId = source.positions.has(c.end_message_id)
            ? c.end_message_id
            : c.start_message_id;
        const startRemap =
            remapEmptyStart(c.start_message_id, endMessageId, source) ??
            remapBoundaryId(c.start_message_id, "start", source);
        const endRemap = remapBoundaryId(endMessageId, "end", source);
        // If either boundary doesn't translate (precedes our migrated
        // range entirely), skip that compartment. The remaining compartments
        // still form a contiguous prefix from the perspective of the trim
        // machinery, just shorter.
        if (!startRemap || !endRemap) continue;
        if (!startRemap.exact || !endRemap.exact || endMessageId !== c.end_message_id) {
            boundariesApproximated++;
        }
        remappedCompartments.push({
            sequence: c.sequence,
            start_message: c.start_message,
            end_message: c.end_message,
            start_message_id: startRemap.piEntryId,
            end_message_id: endRemap.piEntryId,
            title: c.title,
            content: c.content,
            p1: c.p1,
            p2: c.p2,
            p3: c.p3,
            p4: c.p4,
            importance: c.importance,
            episode_type: c.episode_type,
            legacy: c.legacy,
        });
    }

    // The source and the copy count their messages differently, so the message is found
    // again by the time of the note.
    const remappedNotes = sourceNotes.map((note): RemappedNote => {
        const newest = args.sourceMessages
            .filter((message) => message.time_created <= note.created_at)
            .at(-1);
        return {
            ...note,
            anchorEntryId:
                note.anchor_ordinal === null || !newest
                    ? undefined
                    : remapBoundaryId(newest.id, "end", source)?.piEntryId,
        };
    });

    const result: CopyMagicContextStateResult = {
        factsCopied: sourceFacts.length,
        notesCopied: remappedNotes.length,
        boundariesApproximated,
        lastCompartmentEndPiEntryId: remappedCompartments.at(-1)?.end_message_id,
    };

    if (args.dryRun) {
        return { ...result, remappedCompartments, remappedNotes, commit: () => {} };
    }

    // Defer all writes into a single transaction the caller runs AFTER the Pi
    // JSONL file persists. Insert compartments, facts and notes under
    // (harness=<target>, session_id=<new>). The shared DB schema includes
    // `harness TEXT NOT NULL DEFAULT 'opencode'` on these tables, and
    // (session_id, sequence) is UNIQUE on compartments.
    const commit: CopyMagicContextStatePlan["commit"] = ({ previous, stagePath, checksum }) => {
        const insertCompartment = stmt(
            args.cortexkitDb,
            `INSERT INTO compartments (
       session_id, sequence, start_message, end_message,
       start_message_id, end_message_id, title, content,
       p1, p2, p3, p4, importance, episode_type, legacy,
       created_at, harness
     ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
        );
        const insertFact = stmt(
            args.cortexkitDb,
            `INSERT INTO session_facts (
       session_id, category, content, created_at, updated_at, harness
     ) VALUES (?, ?, ?, ?, ?, ?)`,
        );
        args.cortexkitDb.exec("BEGIN IMMEDIATE");
        try {
            // Upsert-shaped replay: a resumed attempt reuses the journal's
            // pi_session_id, and a crash AFTER this transaction committed (but
            // before the staged file reached its final path) leaves rows under
            // it. Replacing any prior rows for this session inside the same
            // transaction keeps the replay idempotent — no UNIQUE collision on
            // compartments(session_id, sequence), no duplicated facts. The id was
            // made for this migration, so every row under it is replaced, also one
            // that an older version stored with another harness label.
            stmt(args.cortexkitDb, "DELETE FROM compartments WHERE session_id = ?").run(
                args.piSessionId,
            );
            stmt(args.cortexkitDb, "DELETE FROM session_facts WHERE session_id = ?").run(
                args.piSessionId,
            );
            for (const c of remappedCompartments) {
                insertCompartment.run(
                    args.piSessionId,
                    c.sequence,
                    c.start_message,
                    c.end_message,
                    c.start_message_id,
                    c.end_message_id,
                    c.title,
                    c.content,
                    c.p1,
                    c.p2,
                    c.p3,
                    c.p4,
                    // Preserve v2 metadata so the decay renderer tiers/decays
                    // migrated history. Without these, rows land legacy=0 + NULL
                    // tiers and the renderer falls back to full `content` for every
                    // tier (no decay, prompt bloat). importance mirrors the schema
                    // default when absent.
                    typeof c.importance === "number" ? c.importance : 50,
                    c.episode_type,
                    c.legacy,
                    args.now,
                    args.targetHarness,
                );
            }
            for (const f of sourceFacts) {
                insertFact.run(
                    args.piSessionId,
                    f.category,
                    f.content,
                    f.created_at,
                    f.updated_at,
                    args.targetHarness,
                );
            }
            if (hasNotes) {
                stmt(
                    args.cortexkitDb,
                    "DELETE FROM notes WHERE session_id = ? AND type = 'session'",
                ).run(args.piSessionId);
                const insertNote = stmt(
                    args.cortexkitDb,
                    `INSERT INTO notes (
       type, status, content, session_id, created_at, updated_at, harness, anchor_ordinal
     ) VALUES ('session', 'active', ?, ?, ?, ?, ?, ?)`,
                );
                for (const note of remappedNotes) {
                    insertNote.run(
                        note.content,
                        args.piSessionId,
                        note.created_at,
                        note.updated_at,
                        args.targetHarness,
                        note.anchor_ordinal,
                    );
                }
            }
            // If another migration replaced this stage or a sweep rolled it
            // back, this attempt must not commit its entry IDs over theirs.
            const updated = stmt(
                args.cortexkitDb,
                `UPDATE migration_pending
                SET phase = 'db_committed', stage_path = ?, content_sha256 = ?
                WHERE migration_key = ? AND pi_session_id = ? AND phase = ?
                  AND stage_path = ? AND content_sha256 = ?`,
            ).run(
                stagePath,
                checksum,
                previous.migration_key,
                previous.pi_session_id,
                previous.phase,
                previous.stage_path,
                previous.content_sha256,
            ) as { changes?: number | bigint };
            ensureJournalRowUpdated(updated);
            args.cortexkitDb.exec("COMMIT");
        } catch (error) {
            args.cortexkitDb.exec("ROLLBACK");
            throw error;
        }
    };

    return { ...result, remappedCompartments, remappedNotes, commit };
}

/** The new chat's messages as the Pi runtime reader numbers them. */
interface PiRuntimeMessages {
    /** The id of the message with ordinal `index + 1`. */
    ids: string[];
    /** The ordinal of the last message that each entry belongs to by itself. */
    ordinalByEntryId: Map<string, number>;
}

/**
 * Number the entries as the Pi runtime reader does, so that the summaries fit
 * what `readSessionChunk` consumes at runtime.
 *
 * The Pi reader (`convertEntriesToRawMessages` in pi-plugin's
 * read-session-pi.ts) walks the JSONL entries and counts RawMessages:
 *   - non-`message` entries (session, model_change, compaction, …) carry no
 *     ordinal at all;
 *   - each user or assistant message entry gets its own ordinal;
 *   - `toolResult` entries get NONE — they fold into the next user entry
 *     (sharing its ordinal), or into a synthetic user turn emitted ahead of
 *     the next assistant entry (consuming its own ordinal), or into a
 *     trailing synthetic user turn;
 *   - unknown roles get their own ordinal without folding pending results.
 *
 * Results that fold into a prompt count for the call in front of it here: a
 * summary that ends with them doesn't cover the prompt, and removing the call
 * from a request takes its results along.
 *
 * MUST stay in lockstep with the reader; the migration tests compare with the
 * reader itself, never with this helper.
 */
function numberAsPiRuntime(entries: readonly PiJson[]): PiRuntimeMessages {
    const ids: string[] = [];
    const ordinalByEntryId = new Map<string, number>();
    // Each migrated call is an entry of its own with its result behind it, so no
    // two results wait at once.
    let result: string | undefined;
    const closeResultTurn = (): void => {
        if (result === undefined) return;
        ordinalByEntryId.set(result, ids.push(`synth-user-${result}`));
        result = undefined;
    };

    for (const entry of entries) {
        const message = entry.message;
        if (
            entry.type !== "message" ||
            typeof entry.id !== "string" ||
            message === null ||
            typeof message !== "object"
        ) {
            // Structural entries never reach the runtime reader's ordinals.
            continue;
        }
        const role = (message as { role?: unknown }).role;
        if (role === "toolResult") {
            result = entry.id;
            continue;
        }
        if (role === "assistant") closeResultTurn();
        if (role === "user" && result !== undefined) {
            ordinalByEntryId.set(result, ids.length);
            result = undefined;
        }
        ordinalByEntryId.set(entry.id, ids.push(entry.id));
    }
    closeResultTurn();
    return { ids, ordinalByEntryId };
}

/**
 * Give each remapped compartment the message numbers and ids that the Pi
 * runtime needs, derived from the FINAL entry array (after
 * insertCompactionMarker ran).
 *
 * Before each run the Pi historian refuses stored compartments that don't
 * begin at message 1 or leave a gap or an overlap, and one whose id isn't the
 * reader's id for its number. So a compartment begins right after the one
 * before it: the first one takes in the migration's own first message, and a
 * message that no summary covered in the source joins the summary behind it.
 * Requests leave out everything up to the newest summary's end, so the agent
 * doesn't see such a message either way.
 *
 * A compartment whose messages all belong to the one before it is left out.
 * It covered nothing that came along, such as hidden notices alone.
 *
 * Boundary entry ids come from the entries built in this same run, so a
 * missing ordinal is a migrator bug and fails loudly (before anything is
 * written).
 */
function applyRuntimeOrdinals(
    { remappedCompartments, remappedNotes }: CopyMagicContextStatePlan,
    entries: readonly PiJson[],
): void {
    const { ids, ordinalByEntryId } = numberAsPiRuntime(entries);
    for (const note of remappedNotes) {
        note.anchor_ordinal = ordinalByEntryId.get(note.anchorEntryId ?? "") ?? null;
    }
    let start = 1;
    const placed = remappedCompartments.filter((compartment) => {
        const end = ordinalByEntryId.get(compartment.end_message_id);
        if (end === undefined) {
            throw new Error(
                `Migration boundary entry ${compartment.end_message_id} has no runtime ordinal; migrator invariant violated`,
            );
        }
        if (end < start) return false;
        compartment.start_message = start;
        compartment.start_message_id = ids[start - 1] as string;
        compartment.end_message = end;
        compartment.end_message_id = ids[end - 1] as string;
        start = end + 1;
        return true;
    });
    remappedCompartments.splice(0, remappedCompartments.length, ...placed);
}

function ensureValidOptions(
    opts: MigrateCliOptions,
): asserts opts is Required<Pick<MigrateCliOptions, "from" | "to" | "session">> &
    MigrateCliOptions {
    if (!opts.from) throw new Error("Missing required flag: --from <opencode>");
    if (!opts.to) throw new Error("Missing required flag: --to <pi|omp>");
    if (opts.from !== "opencode" || (opts.to !== "pi" && opts.to !== "omp")) {
        if ((opts.from === "pi" || opts.from === "omp") && opts.to === "opencode") {
            throw new Error(
                `Migration ${opts.from} → opencode is not yet supported (supported: opencode → pi|omp)`,
            );
        }
        throw new Error(
            `Unsupported migration: ${opts.from} → ${opts.to} (supported: opencode → pi|omp)`,
        );
    }
    if (!opts.session) throw new Error("Missing required flag: --session <id>");
    if (
        opts.maxMessages !== undefined &&
        (!Number.isInteger(opts.maxMessages) || opts.maxMessages <= 0)
    ) {
        throw new Error("--max-messages must be a positive integer");
    }
}

export function migrateOpenCodeSessionToPi(
    opts: MigrateOpenCodeSessionToPiOptions,
): MigrationResult | RecoveredMigrationResult {
    const fs = opts.fs ?? defaultFs();
    const now = opts.now ?? new Date();
    const opencodeDbPath = opts.opencodeDbPath ?? defaultOpenCodeDbPath();
    const piSessionsRoot = opts.piSessionsRoot ?? defaultPiSessionsRoot();
    const ownsDb = !opts.db;
    let db = opts.db;
    const readChat = () => {
        db ??= openExistingDatabase(opencodeDbPath, { readonly: true }) ?? undefined;
        if (!db)
            throw new Error(
                `OpenCode database not found at ${opencodeDbPath}; nothing to migrate.`,
            );
        if (!isOpenCodeV2Store(db)) assertOpenCodeStoreGeneration(db, "v1", opencodeDbPath);
        return fetchRows(db, opts.sessionId, opts.maxMessages);
    };

    // Cortexkit DB: when not provided explicitly, open the canonical
    // shared DB read-write (we'll INSERT into compartments + session_facts).
    // Pass null to skip the cortexkit copy entirely (legacy V1 behavior).
    let cortexkitDb: DatabaseLike | null;
    let ownsCortexkitDb = false;
    let cortexkitSchemaVersionBefore: number | null = null;
    if (opts.cortexkitDb === null) {
        cortexkitDb = null;
    } else if (opts.cortexkitDb !== undefined) {
        cortexkitDb = opts.cortexkitDb;
    } else {
        const cortexkitDbPath = opts.cortexkitDbPath ?? defaultCortexkitDbPath();
        cortexkitDb = opts.dryRun
            ? openExistingContextDatabase(cortexkitDbPath, { readonly: true })
            : openExistingContextDatabaseForMutation(cortexkitDbPath);
        ownsCortexkitDb = cortexkitDb !== null;
        if (cortexkitDb !== null)
            cortexkitSchemaVersionBefore = getPersistedSchemaVersion(cortexkitDb as DatabaseType);
        // If Magic Context has never created context.db, skip the state copy;
        // opening a missing path must not fabricate an empty database.
    }

    try {
        const targetHarness = opts.targetHarness ?? "pi";
        const requestToken = (chat: SourceChat, state: SourceMigrationState) =>
            migrationRequestToken(
                [
                    targetHarness,
                    resolve(piSessionsRoot),
                    resolve(opencodeDbPath),
                    opts.maxMessages,
                    opts.provider,
                    opts.modelId,
                    chat.session.directory ?? chat.session.path ?? process.cwd(),
                ],
                chat,
                state,
            );
        const journalActive = cortexkitDb !== null && !opts.dryRun;
        let recovery: MigrationSweepReport | undefined;
        let migrationKey: string | undefined;
        if (cortexkitDb !== null) assertNoUnmigratedAuthority(cortexkitDb);
        if (journalActive && cortexkitDb !== null) {
            if (!hasMigrationJournal(cortexkitDb)) {
                throw new Error(
                    "context.db has no migration_pending journal (shared schema older than v78). Run a harness session once so the plugin can upgrade the schema, then retry doctor migrate.",
                );
            }
            migrationKey = migrationKeyFor(opts.sessionId, targetHarness);
            let finished: MigrationPendingRow | undefined;
            recovery = sweepPendingMigrations(cortexkitDb, fs, (row) => {
                if (row.migration_key === migrationKey) finished = row;
            });
            if (finished) {
                const oldToken = requestTokenFromStage(finished.stage_path);
                let recovered: RecoveredMigrationResult["recovered"] = "unverified";
                if (oldToken) {
                    try {
                        const chat = readChat();
                        const state = readSourceMigrationState(cortexkitDb, opts.sessionId);
                        recovered = oldToken === requestToken(chat, state) ? "matches" : "differs";
                    } catch {
                        // The file is already recovered even if the source cannot be read.
                    }
                }
                return {
                    recovered,
                    outputPath: finished.final_path,
                    piSessionId: finished.pi_session_id,
                    recovery,
                };
            }
        }

        const chat = readChat();
        const { session, messages, parts, ...source } = chat;
        const model = newestModel(messages, targetHarness);
        const provider = opts.provider ?? model.provider;
        const modelId = opts.modelId ?? model.modelId;
        const cwd = session.directory ?? session.path ?? process.cwd();
        const outputDir = join(piSessionsRoot, projectPathToPiDirSlug(cwd));
        if (cortexkitDb !== null) {
            const boundaryColumns = stmt<{ name: string }>(
                cortexkitDb,
                "PRAGMA table_info(compartments)",
            )
                .all()
                .map((column) => column.name)
                .filter((name) => name === "start_block_index" || name === "end_block_index");
            if (
                boundaryColumns.length > 0 &&
                stmt(
                    cortexkitDb,
                    `SELECT 1 FROM compartments WHERE session_id=? AND (${boundaryColumns.map((name) => `${name} IS NOT NULL`).join(" OR ")}) LIMIT 1`,
                ).get(session.id)
            ) {
                throw new Error(
                    "partial_message_compartments_require_recompaction: cross-host migration cannot translate block boundaries into Pi entries. Recompact the session in TypeScript mode before migrating it.",
                );
            }
        }
        const state =
            cortexkitDb === null ? null : readSourceMigrationState(cortexkitDb, session.id);

        // Journal-backed runs (real cortexkit DB, not a dry run) reconcile any
        // interrupted attempts FIRST, then claim this migration's identity.
        // The sweep runs by phase with no time thresholds; see
        // sweepPendingMigrations for the reconciliation arms.
        let journalResumed = false;
        let piSessionId: string;
        let finalPath: string;
        let journalRow: MigrationPendingRow | undefined;
        let stagePath = "";
        if (migrationKey !== undefined && cortexkitDb !== null && state !== null) {
            const token = requestToken(chat, state);
            const claimed = claimJournalIdentity({
                db: cortexkitDb,
                migrationKey,
                sourceSessionId: session.id,
                targetHarness,
                finalPathFor: (id) =>
                    join(outputDir, `${formatPiFilenameTimestamp(now)}_${id}.jsonl`),
                // Sibling of the sessions root: outside any directory a harness
                // scans for session files, on the same filesystem so the
                // stage→final rename stays atomic.
                stageDir: join(dirname(piSessionsRoot), MIGRATION_STAGE_DIRNAME),
                requestToken: token,
                now: now.getTime(),
            });
            piSessionId = claimed.row.pi_session_id;
            finalPath = claimed.row.final_path;
            journalRow = claimed.row;
            journalResumed = claimed.resumed;
            stagePath = journalRow.stage_path;
            if (journalResumed) {
                if (
                    journalRow.phase !== "db_committed" ||
                    fs.existsSync(finalPath) ||
                    fs.existsSync(stagePath)
                ) {
                    throw new Error(
                        "Another process changed this migration after recovery checked it. Re-run doctor migrate for this session.",
                    );
                }
                // A sweep must still see the old stage as lost until the new
                // file and its remapped state are both ready. Keep the candidate
                // on the filesystem of the previous stage and final path.
                stagePath = newStagePath(dirname(stagePath), token);
            }
        } else {
            piSessionId = generateUuidV7(now);
            finalPath = join(outputDir, `${formatPiFilenameTimestamp(now)}_${piSessionId}.jsonl`);
        }

        const buildResult = buildPiEntries({
            session,
            messages,
            parts,
            now,
            provider,
            modelId,
            targetHarness,
            piSessionId,
            drawEntryId: opts.drawEntryId ?? shortId,
        });
        // Copy magic-context durable state (compartments, facts, notes) to the
        // new Pi session_id when the cortexkit DB is reachable.
        let copyResult: CopyMagicContextStateResult = {
            factsCopied: 0,
            notesCopied: 0,
            boundariesApproximated: 0,
        };
        let plan: CopyMagicContextStatePlan | null = null;
        if (cortexkitDb !== null && state !== null) {
            plan = copyMagicContextState({
                cortexkitDb,
                sourceState: state,
                piSessionId,
                targetHarness,
                messageIdToFirstPiEntryId: buildResult.messageIdToFirstPiEntryId,
                messageIdToLastPiEntryId: buildResult.messageIdToLastPiEntryId,
                sourceMessages: messages,
                undoneMessageIds: source.undoneMessageIds,
                now: now.getTime(),
                dryRun: Boolean(opts.dryRun),
            });
            copyResult = plan;
        }

        const compactionMarker = insertCompactionMarker(
            buildResult.entries,
            copyResult.lastCompartmentEndPiEntryId,
            buildResult.allocateId,
        );
        assertMigrationParentChain(buildResult.entries);

        // Compartment ordinals are derived from the POST-INSERTION entry array
        // (the compaction marker above has mutated it) in the runtime reader's
        // ordinal basis, so what the DB stores is exactly what the Pi read path
        // will consume.
        if (plan) applyRuntimeOrdinals(plan, buildResult.entries);

        const jsonl = `${buildResult.entries.map((entry) => JSON.stringify(entry)).join("\n")}\n`;

        if (!opts.dryRun) {
            if (cortexkitDb !== null && journalRow && plan) {
                const contentSha256 = createHash("sha256").update(jsonl, "utf8").digest("hex");
                const previous = journalResumed
                    ? journalRow
                    : commitStagedChecksum(cortexkitDb, journalRow, contentSha256);
                // A replacement is not discoverable by recovery until commit.
                // If interrupted beforehand, its unreferenced file stays
                // outside the sessions root and cannot shadow the lost stage.
                fs.writeFileAtomic(stagePath, jsonl);
                plan.commit({ previous, stagePath, checksum: contentSha256 });
                fs.mkdirSync(dirname(finalPath), { recursive: true });
                fs.renameSync(stagePath, finalPath);
                stmt(
                    cortexkitDb,
                    `DELETE FROM migration_pending
                    WHERE migration_key = ? AND pi_session_id = ? AND stage_path = ?`,
                ).run(journalRow.migration_key, piSessionId, stagePath);
            } else {
                // No journal (JSONL-only migration without a cortexkit DB):
                // write the session file directly.
                fs.writeFileAtomic(finalPath, jsonl);
            }
        }

        return {
            outputPath: finalPath,
            piSessionId,
            // entries.length - 2 subtracts the leading "session" + "model_change"
            // entries that every Pi JSONL file starts with. The result counts
            // every USER-VISIBLE entry: boundary marker, all migrated message
            // entries, and (when present) the trailing compaction marker. This
            // matches what users see as "migrated entries" in CLI output.
            // Audit tools sometimes flag this as off-by-N because they don't
            // know which entries are structural — that's a false positive.
            messageCount: buildResult.entries.length - 2,
            byteCount: Buffer.byteLength(jsonl, "utf8"),
            sourceMessageCount: source.sourceMessageCount,
            undoneMessageCount: source.undoneMessageCount,
            compartmentsCopied: plan?.remappedCompartments.length ?? 0,
            factsCopied: copyResult.factsCopied,
            notesCopied: copyResult.notesCopied,
            boundariesApproximated: copyResult.boundariesApproximated,
            compactionMarkerWritten: compactionMarker.written,
            compactionBoundaryEntryId: compactionMarker.boundaryEntryId,
            compactionFirstKeptEntryId: compactionMarker.firstKeptEntryId,
            ...(migrationKey !== undefined ? { migrationKey } : {}),
            ...(journalActive ? { journalResumed } : {}),
            ...(recovery !== undefined ? { recovery } : {}),
            ...(cortexkitSchemaVersionBefore !== null && cortexkitDb !== null
                ? {
                      cortexkitSchemaVersionBefore,
                      cortexkitSchemaVersionAfter: getPersistedSchemaVersion(
                          cortexkitDb as DatabaseType,
                      ),
                  }
                : {}),
            dryRun: Boolean(opts.dryRun),
        };
    } finally {
        if (ownsDb) db?.close();
        if (ownsCortexkitDb && cortexkitDb !== null) cortexkitDb.close();
    }
}

export function parseMigrateArgs(args: string[]): MigrateCliOptions {
    const opts: MigrateCliOptions = {};
    for (const token of commandTokens("doctor migrate", args)) {
        if (token.kind !== "option") throw new Error(`Unknown migrate flag: ${token.raw}`);
        const { name: arg, value } = token;
        const readValue = (flag: string): string => {
            if (!value) throw new Error(`Missing value for ${flag}`);
            return value;
        };
        if (arg === "--from") opts.from = readValue(arg);
        else if (arg === "--to") opts.to = readValue(arg);
        else if (arg === "--session") opts.session = readValue(arg);
        else if (arg === "--max-messages") opts.maxMessages = Number(readValue(arg));
        else if (arg === "--dry-run") opts.dryRun = true;
        else if (arg === "--help" || arg === "-h") throw new Error("HELP");
        else throw new Error(`Unknown migrate flag: ${arg}`);
    }
    return opts;
}

export function printMigrateHelp(): void {
    console.log(renderHelp("doctor migrate"));
}

/** Human-readable summary lines for a recovery sweep (used by migrate + doctor). */
export function formatMigrationSweepLines(report: MigrationSweepReport): string[] {
    const lines: string[] = [];
    if (report.rolledForward > 0) {
        lines.push(
            `Recovered ${report.rolledForward} interrupted session migration(s) by completing the staged file rename.`,
        );
    }
    if (report.rolledBack > 0) {
        lines.push(
            `Rolled back ${report.rolledBack} incomplete session migration(s) that never committed shared state.`,
        );
    }
    if (report.completed > 0) {
        lines.push(`Cleared ${report.completed} finished session-migration journal row(s).`);
    }
    for (const row of report.lost) {
        lines.push(
            `LOST session migration content: source ${row.source_session_id} → ${row.target_harness} session ${row.pi_session_id}; expected file ${row.final_path} (sha256 ${row.content_sha256}). Re-run doctor migrate for this session to rebuild it.`,
        );
    }
    return lines;
}

/** What became of interrupted runs, and where the copy that this run leaves behind is. */
export function formatMigrationOutcome(
    result: MigrationResult | RecoveredMigrationResult,
    target: "Pi" | "OMP",
): string[] {
    const rebuiltKey = !result.recovered && result.journalResumed ? result.migrationKey : undefined;
    // The copy that this run rebuilt is reported below, not as lost content.
    const lines = result.recovery
        ? formatMigrationSweepLines({
              ...result.recovery,
              lost: result.recovery.lost.filter((row) => row.migration_key !== rebuiltKey),
          })
        : [];
    if (result.recovered) {
        lines.push(`Recovered ${target} session JSONL: ${result.outputPath}`);
        if (result.recovered !== "matches") {
            const reason =
                result.recovered === "differs"
                    ? "The source or migration options differ from the interrupted run."
                    : "The interrupted run's source and options could not be verified.";
            lines.push(`${reason} Re-run the migration command to make another copy.`);
        }
        return lines;
    }
    if (rebuiltKey) {
        lines.push(
            `The earlier ${target} copy was lost before it was finished; a new copy was made from the current chat at ${result.outputPath}.`,
        );
        return lines;
    }
    const action = result.dryRun ? "Would write" : "Wrote";
    lines.push(`${action} ${target} session JSONL:`, `  path: ${result.outputPath}`);
    return lines;
}

export async function runMigrateCli(args: string[]): Promise<number> {
    try {
        const parsed = parseMigrateArgs(args);
        ensureValidOptions(parsed);
        const target = parsed.to === "omp" ? "OMP" : "Pi";
        const result = migrateOpenCodeSessionToPi({
            sessionId: parsed.session,
            maxMessages: parsed.maxMessages,
            dryRun: parsed.dryRun,
            piSessionsRoot: parsed.to === "omp" ? getOmpSessionsRoot() : undefined,
            targetHarness: parsed.to === "omp" ? "omp" : "pi",
        });
        for (const line of formatMigrationOutcome(result, target)) console.log(line);
        if (result.recovered) return 0;
        console.log(`  pi-compatible session id: ${result.piSessionId}`);
        console.log(`  source messages: ${result.sourceMessageCount}`);
        if (result.undoneMessageCount > 0) {
            console.log(`  left out, undone in OpenCode: ${result.undoneMessageCount}`);
        }
        console.log(`  migrated entries: ${result.messageCount}`);
        console.log(`  bytes: ${result.byteCount}`);
        console.log(`  compartments copied: ${result.compartmentsCopied}`);
        console.log(`  session facts copied: ${result.factsCopied}`);
        console.log(`  session notes copied: ${result.notesCopied}`);
        if (result.cortexkitSchemaVersionBefore !== undefined) {
            console.log(
                `  Magic Context schema: v${result.cortexkitSchemaVersionBefore} → v${result.cortexkitSchemaVersionAfter}`,
            );
        }
        console.log(
            `  compaction marker: ${result.compactionMarkerWritten ? "yes" : "no"}${
                result.compactionMarkerWritten
                    ? ` (boundary: ${result.compactionBoundaryEntryId}, first kept: ${result.compactionFirstKeptEntryId})`
                    : ""
            }`,
        );
        if (result.boundariesApproximated > 0) {
            console.log(
                `  boundaries approximated: ${result.boundariesApproximated} (nearest-at-or-before)`,
            );
        }
        if (result.migrationKey !== undefined) {
            console.log(
                `  journal: ${result.migrationKey.slice(0, 12)}…${
                    result.journalResumed ? " (resumed interrupted attempt)" : ""
                }`,
            );
        }
        if (!result.dryRun) {
            console.log(`${target} may need to be restarted to pick up the new session file.`);
            if (result.cortexkitSchemaVersionBefore !== undefined) {
                console.log(
                    "If OpenCode or another harness is running, restart it before creating new sessions so it reloads the same schema fence.",
                );
            }
        }
        return 0;
    } catch (error) {
        if (error instanceof Error && error.message === "HELP") {
            printMigrateHelp();
            return 0;
        }
        console.error(error instanceof Error ? error.message : String(error));
        console.error(helpHint("doctor migrate"));
        return 1;
    }
}
