import { createHash } from "node:crypto";
import {
    getCandidateToolOwners,
    pickNearestPriorOwner,
} from "../../features/magic-context/storage-tags";
import { expandToolPart } from "../../shared/historian-tool-expansions";
import type { ToolExpansionMap } from "../../shared/historian-tool-template";
import { OMO_INTERNAL_INITIATOR_MARKER } from "../../shared/internal-initiator-marker";
import { sessionLog } from "../../shared/logger";
import type { Database } from "../../shared/sqlite";
import { isSystemDirective, removeSystemReminders } from "../../shared/system-directive";
import { askAnswerLines } from "./ask-answer-notice";
import { rawCommitHashes } from "./compartment-commit-hashes";
import { isHostUnservedRow, markHostUnservedRow } from "./host-served-rows";
import type { V2HistorianReader } from "./raw-historian-read";
import { prewarmRawSessionOrdinalsForDb } from "./raw-ordinal-warmup";
import {
    getMessageTimesFromOpenCodeDb,
    getRawSessionMessageCountFromDb,
    openCodeDbExists,
    withReadOnlySessionDb,
} from "./read-session-db";
import {
    type ChunkBlock,
    compactRole,
    estimateTokens,
    extractCommitHashes,
    extractTexts,
    extractToolCallSummaries,
    extractToolResultBodyTokens,
    formatBlock,
    hasMeaningfulUserText,
    mergeCommitHashes,
    normalizeText,
    type SessionChunkLine,
} from "./read-session-formatting";
import {
    countRawSessionMessageOrdinalsFromDb,
    countStoredRawSessionMessagesFromDb,
    hasRawSessionMessageByIdFromDb,
    leadInFromIds,
    type RawBoundaryEndpoint,
    type RawMessage,
    type RawMessageLeadIn,
    type RawMessageOrdinalAnchor,
    type RawMessageOrdinalEntry,
    type RawMessageParts,
    readRawSeedTailFromDb,
    readRawSessionBoundaryEndpointsFromDb,
    readRawSessionMessageByIdFromDb,
    readRawSessionMessageIdOrdinalsForRangeFromDb,
    readRawSessionMessageIdPageFromDb,
    readRawSessionMessageIdsBeforeFromDb,
    readRawSessionMessageOrdinalByIdFromDb,
    readRawSessionMessageOrdinalPageFromDb,
    readRawSessionMessagePageFromDb,
    readRawSessionMessagePartsByIdFromDb,
    readRawSessionMessageSummaryPageFromDb,
    readRawSessionMessagesFromDb,
    readRawSessionTailFromDb,
} from "./read-session-raw";
import { buildToolArcs } from "./read-session-true-raw-tokens";
import { stripOutsideSteeringWrappers } from "./system-injection-stripper";
import { isFilePart, isTextPart } from "./tag-part-guards";
import { extractToolCallObservation } from "./tool-drop-target";

export { extractTexts, hasMeaningfulUserText } from "./read-session-formatting";

/**
 * Block-tokenization memo.
 *
 * `readSessionChunk` re-tokenizes the TC-chunked eligible tail on every
 * compartment-trigger pass (every `message.updated`). The eligible window is
 * anchored at `lastCompartmentEnd + 1` and built forward, so every block BEHIND
 * the growing tail produces a byte-identical `formatBlock` string pass after
 * pass — re-running the BPE tokenizer on them is pure waste (≈100ms on a large
 * tool-heavy session). This memo is CONTENT-ADDRESSED on the exact block text,
 * so the token count is identical to a fresh `estimateTokens` call (no
 * semantic/threshold change) — only NEW or changed blocks (the tail edge) reach
 * the tokenizer. The cached value cannot substitute the per-tag token store:
 * that store counts FULL content, this counts the TC-chunked form (tool outputs
 * collapsed to one-line summaries), a deliberately different quantity.
 *
 * Bounded LRU so it can't grow without limit across sessions; full-string keys
 * (no hashing) keep it exact with zero collision risk. A budget-capped chunk is
 * a few dozen blocks, so a few active sessions sit far under the cap.
 */
const BLOCK_TOKEN_MEMO_MAX = 2048;
const blockTokenMemo = new Map<string, number>();
function estimateBlockTokens(blockText: string): number {
    const cached = blockTokenMemo.get(blockText);
    if (cached !== undefined) {
        // Refresh recency (Map preserves insertion order → re-insert = most-recent).
        blockTokenMemo.delete(blockText);
        blockTokenMemo.set(blockText, cached);
        return cached;
    }
    const count = estimateTokens(blockText);
    if (blockTokenMemo.size >= BLOCK_TOKEN_MEMO_MAX) {
        const oldest = blockTokenMemo.keys().next().value;
        if (oldest !== undefined) blockTokenMemo.delete(oldest);
    }
    blockTokenMemo.set(blockText, count);
    return count;
}

interface RawMessageCacheEntry {
    messages: RawMessage[];
    coveredFromOrdinal: number;
    /** Inclusive coverage end; null means the whole session snapshot was read. */
    coveredToOrdinal: number | null;
}

let activeRawMessageCache: Map<string, RawMessageCacheEntry> | null = null;
// Parallel to activeRawMessageCache, lifecycle-bound to the same scope. Holds the
// ABSOLUTE session message count when the cached array is a TAIL-ONLY slice (so
// `.length` would undercount). Consumers that need the true total read it via
// getCachedAbsoluteMessageCount; null means "no tail slice active → use the
// array length".
let activeAbsoluteCountCache: Map<string, number> | null = null;

export interface RawMessageWorkerSource {
    kind: "opencode2";
    path: string;
    historian?: V2HistorianReader;
}

/** Where a raw message sits, who sent it and when, without its content. */
export interface RawMessageOutline extends Pick<RawMessage, "ordinal" | "id" | "role"> {
    createdAt?: number | null;
    /** Call ids of the tool results folded into this message. */
    resultCallIds?: readonly string[];
}

/**
 * Per-session source override for raw message reading.
 *
 * The default implementation of `readRawSessionMessages(sessionId)` reads
 * from OpenCode's session DB via `withReadOnlySessionDb`. Other harnesses
 * (e.g. Pi) provide their session data through a different surface
 * (`pi.sessionManager.getBranch()`), so they register a per-session
 * provider here BEFORE invoking any code path that calls the shared
 * `readRawSessionMessages` / `getRawSessionMessageCount` /
 * `getProtectedTailStartOrdinal` / `readSessionChunk` helpers.
 *
 * The registry is lookup-by-sessionId: a registered provider takes
 * precedence over the OpenCode-DB default. Sessions never registered
 * here continue to read from OpenCode's DB (existing behavior).
 *
 * Lifecycle: providers should be registered for the duration of one
 * historian/trigger evaluation and unregistered afterward to avoid
 * leaking session state across unrelated plugin instances. The
 * `withSessionMessageProvider` helper enforces this by wrapping a
 * scope.
 */
export interface RawMessageProvider {
    /** Workers use only this explicitly supplied read-only source, never database discovery. */
    workerSource?: RawMessageWorkerSource;
    readMessages(): RawMessage[];
    /**
     * The same messages, in the same order, without their content. For hosts
     * where reading content is expensive; falls back to readMessages().
     */
    readMessageOutline?: () => RawMessageOutline[];
    readMessagePage?: (
        afterOrdinal: number,
        limit: number,
        finalWatermark: number,
        after?: RawMessageOrdinalAnchor,
    ) => RawMessage[];
    /** A single source traversal; iterator cleanup must release resources on early exit. */
    iterateMessageRange?: (fromOrdinal: number, toOrdinal: number) => Iterable<RawMessage>;
    /** Background consumers use async iteration so scans can yield between reads to process host input. */
    iterateMessageRangeAsync?: (
        fromOrdinal: number,
        toOrdinal: number,
    ) => AsyncIterable<RawMessage>;
    readMessageById?: (messageId: string) => RawMessage | null;
    readMessagePartsById?: (messageId: string) => RawMessageParts | null;
    hasMessageById?: (messageId: string) => boolean;
    readMessageOrdinalById?: (messageId: string) => number | null;
    /** Persisted ordering key, including directory-change notices not numbered for history compression. */
    readMessageOrderById?: (messageId: string) => number | null;
    readMessageIdOrdinals?: () => Map<string, number>;
    readMessageIdOrdinalsForRange?: (fromOrdinal: number, toOrdinal: number) => Map<string, number>;
    /** The provider owns scheduling: persistent-store scans must run off the serving thread. */
    readMessageIdOrdinalsForRangeOffThread?: (
        fromOrdinal: number,
        toOrdinal: number,
    ) => Promise<Map<string, number>>;
    readMessageOrdinalPage?: (
        after: RawMessageOrdinalAnchor | null,
        limit: number,
    ) => RawMessageOrdinalEntry[];
    /** Optional fast count path; falls back to readMessages().length. */
    getMessageCount?: () => number;
    /** Stored row count including compaction summaries, used for ordinal drift detection. */
    getStoredMessageCount?: () => number;
    /**
     * Id of the row a request carries in place of a stored compartment boundary.
     * Only hosts that store rows they never serve by id implement it; null means
     * keep the stored id.
     */
    readServedBoundaryId?: (messageId: string) => string | null;
}

/**
 * Provider contract for OpenCode 2 context passes. Every operation is SQL-bounded;
 * the all-history conversion read is intentionally absent from this interface.
 */
export interface BoundedRawMessageProvider {
    workerSource?: RawMessageWorkerSource;
    readMessagePage(
        afterOrdinal: number,
        limit: number,
        finalWatermark: number,
        after?: RawMessageOrdinalAnchor,
    ): RawMessage[];
    readMessageById(messageId: string): RawMessage | null;
    readMessagePartsById(messageId: string): RawMessageParts | null;
    hasMessageById(messageId: string): boolean;
    readMessageOrdinalById(messageId: string): number | null;
    readMessageOrderById?: (messageId: string) => number | null;
    readMessageIdOrdinalsForRange(fromOrdinal: number, toOrdinal: number): Map<string, number>;
    readMessageOrdinalPage(
        after: RawMessageOrdinalAnchor | null,
        limit: number,
    ): RawMessageOrdinalEntry[];
    getMessageCount(): number;
    getStoredMessageCount(): number;
    readServedBoundaryId?: (messageId: string) => string | null;
}

/** The readers in use per session. The last one is read; the others wait behind it. */
const sessionProviders = new Map<string, { provider: RawMessageProvider; scopes: number }[]>();

function currentProvider(sessionId: string): RawMessageProvider | undefined {
    return sessionProviders.get(sessionId)?.at(-1)?.provider;
}

/**
 * Map a stored compartment boundary id to the message id a request actually
 * carries for it. Identity for every host whose raw rows are all served by id.
 */
export function resolveHostServedBoundaryId(sessionId: string, messageId: string): string {
    if (messageId.length === 0) return messageId;
    return currentProvider(sessionId)?.readServedBoundaryId?.(messageId) ?? messageId;
}

/** Whether this session has an explicit non-OpenCode raw-history source. */
export function hasRawMessageProvider(sessionId: string): boolean {
    return sessionProviders.has(sessionId);
}

export function rawMessageWorkerSource(sessionId: string): RawMessageWorkerSource | undefined {
    return currentProvider(sessionId)?.workerSource;
}

export function rawMessageOffThreadRangeReader(
    sessionId: string,
): RawMessageProvider["readMessageIdOrdinalsForRangeOffThread"] {
    const provider = currentProvider(sessionId);
    return provider?.readMessageIdOrdinalsForRangeOffThread?.bind(provider);
}

/**
 * Register a per-session source for raw message reading. Returns an
 * unregister function. Pass-through harnesses (OpenCode) never call
 * this; only Pi/future harnesses install themselves before triggering
 * historian.
 * The provider registered last is read. Registering one again shares its
 * lifetime across scopes and makes it the current one. When the current one's
 * last scope ends, the one before it is read again, if its owner still uses it:
 * on Pi, a turn's context pass and a running /ctx-wrapup overlap, and each must
 * find a reader after the other has finished.
 */
export function setRawMessageProvider(sessionId: string, provider: RawMessageProvider): () => void {
    const registrations = sessionProviders.get(sessionId) ?? [];
    sessionProviders.set(sessionId, registrations);
    const known = registrations.findIndex((entry) => entry.provider === provider);
    const [registration] =
        known === -1 ? [{ provider, scopes: 0 }] : registrations.splice(known, 1);
    registration.scopes += 1;
    registrations.push(registration);
    let active = true;
    return () => {
        if (!active) return;
        active = false;
        registration.scopes -= 1;
        if (registration.scopes > 0) return;
        registrations.splice(registrations.indexOf(registration), 1);
        if (registrations.length === 0) sessionProviders.delete(sessionId);
    };
}

// One wrapper per bounded provider, so registering the same provider twice
// reaches setRawMessageProvider with the same object and shares its lifetime
// instead of replacing it.
const boundedProviderWrappers = new WeakMap<BoundedRawMessageProvider, RawMessageProvider>();

export function setBoundedRawMessageProvider(
    sessionId: string,
    provider: BoundedRawMessageProvider,
): () => void {
    let wrapper = boundedProviderWrappers.get(provider);
    if (!wrapper) {
        wrapper = {
            ...provider,
            readMessages: () => {
                throw new Error(
                    "Bounded raw-message providers cannot read complete history; full reads are reserved for store-generation conversion",
                );
            },
        };
        boundedProviderWrappers.set(provider, wrapper);
    }
    return setRawMessageProvider(sessionId, wrapper);
}

/**
 * Run `fn` with a temporary per-session provider override. Cleans up
 * on return regardless of throw — preferred over manual
 * `setRawMessageProvider` / `cleanup()` pairs.
 *
 * ASYNC-SAFE: if `fn` returns a promise, cleanup is deferred until that promise
 * settles, so the provider stays registered for the WHOLE async scope. A bare
 * synchronous `finally` would unregister at `fn`'s FIRST `await` (the function
 * returns a pending promise immediately), leaving later awaited reads —
 * e.g. Pi's awaited publication drop-queue traversal — with no
 * provider, so they fall through to OpenCode's session DB. For a Pi session
 * that DB is the wrong source (empty), and on a Pi-only install it does not
 * exist at all, throwing `unable to open database file`.
 */
export function withRawMessageProvider<T>(
    sessionId: string,
    provider: RawMessageProvider,
    fn: () => T,
): T {
    const cleanup = setRawMessageProvider(sessionId, provider);
    let result: T;
    try {
        result = fn();
    } catch (error) {
        cleanup();
        throw error;
    }
    if (
        result !== null &&
        typeof result === "object" &&
        typeof (result as { then?: unknown }).then === "function"
    ) {
        return (result as unknown as Promise<unknown>).finally(cleanup) as unknown as T;
    }
    cleanup();
    return result;
}

/**
 * Strip system-reminder blocks and OMO markers from user text for chunk
 * compaction. OpenCode 1.17.8 and older wrapped a user message sent mid-run in a
 * reminder whose body is the user's own words; that wrapper is kept verbatim,
 * as stripSystemInjection keeps it, so the message is not dropped as noise.
 */
export function cleanUserText(text: string): string {
    return stripOutsideSteeringWrappers(text, (segment) =>
        removeSystemReminders(segment).replace(OMO_INTERNAL_INITIATOR_MARKER, ""),
    ).trim();
}

/**
 * The answer lines the chunk reader appends to a user message, one per answer
 * notice in its raw text, normalized like every other user text.
 */
function answerLineParts(rawText: string): string[] {
    return askAnswerLines(rawText)
        .map(normalizeText)
        .filter((value) => value.length > 0);
}

/**
 * The chunk reader's noise gate. It matches hasMeaningfulUserText but cleans
 * text with cleanUserText, so a steering-wrapped user message counts as the
 * user's words. The shared predicate is left as is because it also decides
 * protected-tail boundaries on the transform path.
 */
function hasMeaningfulChunkUserText(parts: unknown[]): boolean {
    for (const part of parts) {
        if (part === null || typeof part !== "object") continue;
        const candidate = part as Record<string, unknown>;
        if (candidate.type !== "text" || typeof candidate.text !== "string") continue;
        if (candidate.ignored === true) continue;
        const cleaned = cleanUserText(candidate.text);
        if (!cleaned) continue;
        if (isSystemDirective(cleaned)) continue;
        return true;
    }
    // A message that held only an answer notice cleans to nothing, but it carries
    // a decision the user made, so it is not noise.
    return parts.some(
        (part) =>
            part !== null &&
            typeof part === "object" &&
            (part as Record<string, unknown>).type === "text" &&
            typeof (part as Record<string, unknown>).text === "string" &&
            (part as Record<string, unknown>).ignored !== true &&
            askAnswerLines((part as Record<string, unknown>).text as string).length > 0,
    );
}

type ToolPartExpansion = (part: unknown) => string | null;
type RenderedChunkMessage = {
    role: string;
    text: string;
    commitHashes: string[];
    hasNarrative: boolean;
};

function renderChunkMessage(
    msg: RawMessage,
    expand: ToolPartExpansion | undefined,
    expandedResults?: ReadonlySet<unknown>,
): RenderedChunkMessage | null {
    // As in the Rust reader, host instructions supply coverage but no summary text.
    if (msg.role === "system") return null;
    // A notification has no user text to summarize. Keep its tool calls in the assistant flow.
    if (msg.role === "user" && !hasMeaningfulChunkUserText(msg.parts)) {
        const summaries = msg.parts.flatMap((part) => {
            if (expandedResults?.has(part)) return [];
            const expansion = expand?.(part) ?? null;
            return expansion === null ? extractToolCallSummaries([part]) : [`TC: ${expansion}`];
        });
        return summaries.length === 0
            ? null
            : { role: "A", text: summaries.join(" / "), commitHashes: [], hasNarrative: false };
    }

    const normalize = (text: string) =>
        normalizeText(msg.role === "user" ? cleanUserText(text) : text);
    const rawTexts = extractTexts(msg.parts);
    const textParts = rawTexts.map(normalize).filter(Boolean);
    const answerParts = msg.role === "user" ? rawTexts.flatMap(answerLineParts) : [];
    const allParts = expand
        ? msg.parts.flatMap((part) => {
              if (expandedResults?.has(part)) return [];
              const expansion = expand(part);
              if (expansion !== null) return [`TC: ${expansion}`];
              const texts = extractTexts([part]).map(normalize).filter(Boolean);
              // Cleaning removes the reminder, but its answer belongs adjacent to the user's text.
              if (msg.role === "user") texts.push(...extractTexts([part]).flatMap(answerLineParts));
              return texts.length || textParts.length ? texts : extractToolCallSummaries([part]);
          })
        : [
              ...textParts,
              ...answerParts,
              ...(textParts.length === 0 ? extractToolCallSummaries(msg.parts) : []),
          ];
    // Tool previews and other parts cannot supply the missing half of a mention.
    // Keep hashes inline: the block label alone loses which change went where.
    const text = allParts.join(" / ");
    return text
        ? {
              role: compactRole(msg.role),
              text,
              commitHashes: msg.role === "assistant" ? extractCommitHashes(rawTexts) : [],
              hasNarrative: textParts.length > 0 || answerParts.length > 0,
          }
        : null;
}

function hashChunkMessage(msg: RawMessage, rendered: RenderedChunkMessage | null): string {
    return createHash("sha256")
        .update(
            JSON.stringify([
                msg.id,
                msg.ordinal,
                rendered?.role,
                rendered?.text,
                rendered?.commitHashes,
            ]),
        )
        .digest("hex");
}

export function digestHistorianInputMessage(
    msg: RawMessage,
    expandTools?: ToolExpansionMap,
): string {
    return hashChunkMessage(
        msg,
        renderChunkMessage(msg, (part) => expandToolPart(part, expandTools)),
    );
}

function expandedChunkRenderer(messages: readonly RawMessage[], expandTools?: ToolExpansionMap) {
    // Keep split tool previews on the invocation, without mutating the raw parts.
    const expandedParts = new Map<unknown, string | null>();
    const expandedResults = new Set<unknown>();
    const calls = new Map<string, Record<string, unknown>>();
    for (const message of messages)
        for (const part of message.parts) {
            if (!part || typeof part !== "object") continue;
            const p = part as Record<string, unknown>;
            if (p.type !== "tool") continue;
            const state = p.state as Record<string, unknown> | undefined;
            if (state?.input !== undefined && typeof p.callID === "string") calls.set(p.callID, p);
            expandedParts.set(part, expandToolPart(part, expandTools));
            if (
                state?.input === undefined &&
                state?.output !== undefined &&
                typeof p.callID === "string"
            ) {
                const call = calls.get(p.callID);
                if (!call) continue;
                const expansion = expandToolPart(
                    { ...call, state: { ...(call.state as object), output: state.output } },
                    expandTools,
                );
                if (expansion !== null) {
                    expandedParts.set(call, expansion);
                    expandedResults.add(part);
                }
                calls.delete(p.callID);
            }
        }
    return (message: RawMessage) =>
        renderChunkMessage(message, (part) => expandedParts.get(part) ?? null, expandedResults);
}

export type ReadHistorianInputRange = (fromOrdinal: number, toOrdinal: number) => RawMessage[];

/** Re-render the original raw window without reselecting it with the token budget. */
export function matchesRenderedHistorianInput(
    readRange: ReadHistorianInputRange,
    start: number,
    end: number,
    expected: ReadonlyMap<number, string>,
    expandTools?: ToolExpansionMap,
): boolean {
    const from = Math.max(1, start - 1);
    const messages = readRange(from, end);
    if (messages.length !== end - from + 1) return false;
    const render = expandedChunkRenderer(messages, expandTools);
    let remaining = expected.size;
    for (const [index, message] of messages.entries()) {
        if (message.ordinal !== from + index) return false;
        const digest = expected.get(message.ordinal);
        if (digest === undefined) continue;
        if (digest !== hashChunkMessage(message, render(message))) return false;
        remaining--;
    }
    return remaining === 0;
}

export interface SessionChunk {
    startIndex: number;
    endIndex: number;
    startMessageId: string;
    endMessageId: string;
    messageCount: number;
    tokenEstimate: number;
    /** The formatted chunk exceeds its budget and contains completed tool arcs; do not clip its text afterward. */
    oversizeAtomicUnit?: boolean;
    hasMore: boolean;
    text: string;
    lines: SessionChunkLine[];
    inputDigests?: ReadonlyMap<number, string>;
    /** Raw rows positively excluded by the reader when the entire chunk has no content. */
    filteredNoiseLines?: SessionChunkLine[];
    /** Number of distinct commit clusters — assistant blocks with commits separated by meaningful user turns */
    commitClusterCount: number;
    /**
     * Contiguous ranges of raw message ordinals whose visible chunk content was
     * tool-only (TC: lines, no narrative text). Historian frequently skips such
     * ranges entirely — that's safe, so validation absorbs gaps that fall fully
     * within these ranges regardless of size. Gaps outside these ranges still
     * fail validation and trigger a repair retry.
     */
    toolOnlyRanges: Array<{ start: number; end: number }>;
    /** Completed call/result ranges visible in the raw snapshot, including results past this chunk. */
    completedToolArcs: Array<{ start: number; end: number }>;
    /** Character boundaries for omitted tool-result bodies, used only by pathological window fitting. */
    toolResultBoundaries?: Array<{
        ordinal: number;
        sourceOffset: number;
        bodyTokens: number;
    }>;
}

export function withRawSessionMessageCache<T>(fn: () => T): T {
    const outerCache = activeRawMessageCache;
    if (!outerCache) {
        activeRawMessageCache = new Map();
        activeAbsoluteCountCache = new Map();
    }

    try {
        return fn();
    } finally {
        if (!outerCache) {
            activeRawMessageCache = null;
            activeAbsoluteCountCache = null;
        }
    }
}

export function readRawSessionMessages(sessionId: string): RawMessage[] {
    if (activeRawMessageCache) {
        const cached = activeRawMessageCache.get(sessionId);
        if (cached?.coveredFromOrdinal === 1 && cached.coveredToOrdinal === null) {
            return cached.messages;
        }

        const messages = readRawSessionMessagesFromSource(sessionId);
        if (!cached) {
            activeRawMessageCache.set(sessionId, {
                messages,
                coveredFromOrdinal: 1,
                coveredToOrdinal: null,
            });
        }
        return messages;
    }

    return readRawSessionMessagesFromSource(sessionId);
}

/** readRawSessionMessages for callers that need only ids, roles and order. */
export function readRawSessionMessageOutline(sessionId: string): readonly RawMessageOutline[] {
    return currentProvider(sessionId)?.readMessageOutline?.() ?? readRawSessionMessages(sessionId);
}

export function readRawSessionMessagePage(
    sessionId: string,
    afterOrdinal: number,
    limit: number,
    finalWatermark: number,
    after?: RawMessageOrdinalAnchor,
): RawMessage[] {
    const provider = currentProvider(sessionId);
    if (provider?.readMessagePage) {
        return provider.readMessagePage(afterOrdinal, limit, finalWatermark, after);
    }
    if (provider) {
        return provider
            .readMessages()
            .filter(
                (message) => message.ordinal > afterOrdinal && message.ordinal <= finalWatermark,
            )
            .slice(0, limit);
    }
    if (!openCodeDbExists()) return [];
    return withReadOnlySessionDb((db) =>
        readRawSessionMessagePageFromDb(db, sessionId, afterOrdinal, limit, finalWatermark, after),
    );
}

export function getRawSessionMessageOrdinalCount(sessionId: string): number {
    const provider = currentProvider(sessionId);
    if (provider) {
        if (provider.getMessageCount) return provider.getMessageCount();
        const messages = provider.readMessages();
        return messages.reduce(
            (maximum, message) => Math.max(maximum, message.ordinal),
            messages.length,
        );
    }
    if (!openCodeDbExists()) return 0;
    return withReadOnlySessionDb((db) => countRawSessionMessageOrdinalsFromDb(db, sessionId));
}

const RAW_MESSAGE_RANGE_PAGE_SIZE = 100;

type TriggerReadPath = "anchored" | "full";
let activeTriggerRead:
    | { sessionId: string; rows: number; durationMs: number; path: TriggerReadPath }
    | undefined;

export function withTriggerRawReadMeasurement<T>(sessionId: string, trigger: () => T): T {
    if (rawMessageWorkerSource(sessionId)?.kind !== "opencode2") return trigger();
    const prior = activeTriggerRead;
    const measurement = { sessionId, rows: 0, durationMs: 0, path: "anchored" as TriggerReadPath };
    activeTriggerRead = measurement;
    try {
        return trigger();
    } finally {
        activeTriggerRead = prior;
        if (measurement.durationMs > 20) {
            const { path, rows, durationMs } = measurement;
            sessionLog(
                sessionId,
                `historian trigger raw read: path=${path} rows=${rows} duration_ms=${durationMs.toFixed(1)}`,
            );
        }
    }
}

function measureTriggerRead(
    sessionId: string,
    path: TriggerReadPath,
    read: () => RawMessage[],
): RawMessage[] {
    const measurement = activeTriggerRead;
    if (measurement?.sessionId !== sessionId) return read();
    if (path === "full") measurement.path = path;
    const start = performance.now();
    try {
        const messages = read();
        measurement.rows += messages.length;
        return messages;
    } finally {
        measurement.durationMs += performance.now() - start;
    }
}

export function readRawSessionMessageRangeFromSource(
    sessionId: string,
    fromOrdinal: number,
    toOrdinal: number,
    triggerPath: TriggerReadPath = "full",
): RawMessage[] {
    return measureTriggerRead(sessionId, triggerPath, () =>
        readRawRangeFromSource(sessionId, fromOrdinal, toOrdinal),
    );
}

function readRawRangeFromSource(
    sessionId: string,
    fromOrdinal: number,
    toOrdinal: number,
): RawMessage[] {
    const provider = currentProvider(sessionId);
    if (provider?.iterateMessageRange)
        return [...provider.iterateMessageRange(fromOrdinal, toOrdinal)];
    if (provider && !provider.readMessagePage) {
        return provider
            .readMessages()
            .filter((message) => message.ordinal >= fromOrdinal && message.ordinal <= toOrdinal);
    }
    if (!provider && !openCodeDbExists()) return [];

    const messages: RawMessage[] = [];
    let afterOrdinal = fromOrdinal - 1;
    let after: RawMessageOrdinalAnchor | undefined;
    while (afterOrdinal < toOrdinal) {
        const limit = Math.min(RAW_MESSAGE_RANGE_PAGE_SIZE, toOrdinal - afterOrdinal);
        const page = provider?.readMessagePage
            ? provider.readMessagePage(afterOrdinal, limit, toOrdinal, after)
            : withReadOnlySessionDb((db) =>
                  readRawSessionMessagePageFromDb(
                      db,
                      sessionId,
                      afterOrdinal,
                      limit,
                      toOrdinal,
                      after,
                  ),
              );
        if (page.length === 0) break;
        let nextOrdinal = afterOrdinal;
        for (const message of page) {
            if (message.ordinal < fromOrdinal || message.ordinal > toOrdinal) continue;
            messages.push(message);
            nextOrdinal = Math.max(nextOrdinal, message.ordinal);
        }
        if (nextOrdinal <= afterOrdinal) break;
        afterOrdinal = nextOrdinal;
        const last = page.at(-1);
        after = last ? { timeCreated: last.createdAt ?? 0, id: last.id } : undefined;
    }
    return messages;
}

/** Messages per page for the streaming visitors below. */
export const RAW_MESSAGE_VISIT_PAGE_SIZE = 50;

/**
 * Visit the messages in [fromOrdinal, toOrdinal] in order, one bounded page at a
 * time, until `visit` returns false. Memory stays at one page whatever the
 * session or range size, unlike reading the range into one array.
 *
 * `summary: true` reads OpenCode's store through the summary projection: text
 * parts (cut to a bounded length) and tool parts reduced to what a `TC:` line
 * shows, with outputs, metadata, reasoning, and file payloads left in SQLite.
 * A registered provider (Pi) serves its own parts unchanged.
 */
export function visitRawSessionMessages(
    sessionId: string,
    fromOrdinal: number,
    toOrdinal: number,
    visit: (message: RawMessage) => boolean,
    options: { summary?: boolean; pageSize?: number } = {},
): void {
    const from = Math.max(1, Math.floor(fromOrdinal));
    const to = Math.floor(toOrdinal);
    if (to < from) return;
    const provider = currentProvider(sessionId);
    if (provider?.iterateMessageRange) {
        for (const message of provider.iterateMessageRange(from, to)) {
            if (!visit(message)) return;
        }
        return;
    }
    if (provider && !provider.readMessagePage) {
        for (const message of provider.readMessages()) {
            if (message.ordinal < from || message.ordinal > to) continue;
            if (!visit(message)) return;
        }
        return;
    }
    for (const page of readRawVisitPages(sessionId, from, to, options)) {
        for (const message of page) {
            if (message.ordinal >= from && message.ordinal <= to && !visit(message)) return;
        }
    }
}

function* readRawVisitPages(
    sessionId: string,
    from: number,
    to: number,
    options: { summary?: boolean; pageSize?: number },
): Generator<RawMessage[]> {
    const provider = currentProvider(sessionId);
    if (!provider && !openCodeDbExists()) return;

    const pageSize = Math.max(1, Math.floor(options.pageSize ?? RAW_MESSAGE_VISIT_PAGE_SIZE));
    let afterOrdinal = from - 1;
    let after: RawMessageOrdinalAnchor | undefined;
    while (afterOrdinal < to) {
        const limit = Math.min(pageSize, to - afterOrdinal);
        const cursor = afterOrdinal;
        const page = provider?.readMessagePage
            ? provider.readMessagePage(cursor, limit, to, after)
            : withReadOnlySessionDb((db) =>
                  options.summary
                      ? readRawSessionMessageSummaryPageFromDb(
                            db,
                            sessionId,
                            cursor,
                            limit,
                            to,
                            after,
                        )
                      : readRawSessionMessagePageFromDb(db, sessionId, cursor, limit, to, after),
              );
        if (page.length === 0) return;
        yield page;
        let nextOrdinal = afterOrdinal;
        for (const message of page) {
            if (message.ordinal < from || message.ordinal > to) continue;
            nextOrdinal = Math.max(nextOrdinal, message.ordinal);
        }
        if (nextOrdinal <= afterOrdinal) return;
        afterOrdinal = nextOrdinal;
        const last = page.at(-1);
        after = last ? { timeCreated: last.createdAt ?? 0, id: last.id } : undefined;
    }
}

/** Use async iteration for background seeds, or the existing visitor for synchronous providers. */
export async function visitRawSessionMessagesAsync(
    sessionId: string,
    fromOrdinal: number,
    toOrdinal: number,
    visit: (message: RawMessage) => boolean,
    options: { summary?: boolean; pageSize?: number; yieldBetweenPages?: boolean } = {},
): Promise<void> {
    const from = Math.max(1, Math.floor(fromOrdinal));
    const to = Math.floor(toOrdinal);
    if (to < from) return;
    const provider = currentProvider(sessionId);
    if (provider?.iterateMessageRangeAsync) {
        for await (const message of provider.iterateMessageRangeAsync(from, to)) {
            if (!visit(message)) return;
        }
        return;
    }
    if (!options.yieldBetweenPages || (provider && !provider.readMessagePage)) {
        visitRawSessionMessages(sessionId, from, to, visit, options);
        return;
    }
    for (const page of readRawVisitPages(sessionId, from, to, options)) {
        for (const message of page) {
            if (message.ordinal < from || message.ordinal > to) continue;
            if (!visit(message)) return;
        }
        if ((page.at(-1)?.ordinal ?? to) < to) await yieldRawSessionTagKeyPage();
    }
}

/** Read the requested absolute-ordinal interval from cache and source as needed. */
export function readRawSessionMessageRange(
    sessionId: string,
    fromOrdinal: number,
    toOrdinal: number,
): RawMessage[] {
    const from = Math.max(1, Math.floor(fromOrdinal));
    const to = Math.floor(toOrdinal);
    if (to < from) return [];

    const cached = activeRawMessageCache?.get(sessionId);
    if (!cached) return readRawSessionMessageRangeFromSource(sessionId, from, to);

    const coveredTo = cached.coveredToOrdinal ?? Number.POSITIVE_INFINITY;
    const overlapFrom = Math.max(from, cached.coveredFromOrdinal);
    const overlapTo = Math.min(to, coveredTo);
    if (overlapTo < overlapFrom) {
        return readRawSessionMessageRangeFromSource(sessionId, from, to);
    }

    const messages: RawMessage[] = [];
    if (from < overlapFrom) {
        messages.push(...readRawSessionMessageRangeFromSource(sessionId, from, overlapFrom - 1));
    }
    messages.push(
        ...cached.messages.filter(
            (message) => message.ordinal >= overlapFrom && message.ordinal <= overlapTo,
        ),
    );
    if (overlapTo < to) {
        messages.push(...readRawSessionMessageRangeFromSource(sessionId, overlapTo + 1, to));
    }
    return messages;
}

readRawSessionMessages.readPage = readRawSessionMessagePage;
readRawSessionMessages.getCount = getRawSessionMessageOrdinalCount;
readRawSessionMessages.prepare = prepareRawSessionOrdinals;
readRawSessionMessages.readIds = readRawSessionMessageIdPage;
readRawSessionMessages.findPartsById = readRawSessionMessagePartsById;
readRawSessionMessages.readBefore = readRawSessionMessagesBefore;

/** Ids by position, without parts. Undefined when this process has no OpenCode 1 store. */
function readRawSessionMessageIdPage(
    sessionId: string,
    afterOrdinal: number,
    limit: number,
): string[] | undefined {
    if (sessionProviders.has(sessionId) || !openCodeDbExists()) return undefined;
    return withReadOnlySessionDb((db) =>
        readRawSessionMessageIdPageFromDb(db, sessionId, afterOrdinal, limit),
    );
}

/** The messages directly in front of one, found from its own key and not by position. */
function readRawSessionMessagesBefore(
    sessionId: string,
    message: RawMessage,
    distance: number,
): RawMessageLeadIn | null {
    const { id, createdAt } = message;
    if (typeof createdAt !== "number" || sessionProviders.has(sessionId) || !openCodeDbExists())
        return null;
    return withReadOnlySessionDb((db) =>
        leadInFromIds(
            message,
            distance,
            readRawSessionMessageIdsBeforeFromDb(
                db,
                sessionId,
                { id, timeCreated: createdAt },
                distance,
            ),
            (previous) => readRawSessionMessagePartsByIdFromDb(db, sessionId, previous),
        ),
    );
}

/**
 * Prepare rank checkpoints on a worker for every newly touched file session.
 * The caller waits at most 250 ms asynchronously; the worker continues after
 * that deadline. False means defer or retry: a synchronous count never falls
 * back to an unbounded scan. Registered providers and absent OpenCode stores
 * need no SQLite preparation.
 */
export async function prepareRawSessionOrdinals(sessionId: string): Promise<boolean> {
    if (currentProvider(sessionId)) return true;
    if (!openCodeDbExists()) return true;
    const db = withReadOnlySessionDb((connection) => connection);
    let timer: ReturnType<typeof setTimeout> | undefined;
    const deadline = Date.now() + 250;
    const prepare = async () => {
        // Streaming writes can supersede a scan just before a tool reads history.
        // Retry within the same deadline rather than returning a warming response
        // after one short race; never install ranks from the superseded snapshot.
        for (let attempt = 0; attempt < 3 && Date.now() < deadline; attempt++) {
            if ((await prewarmRawSessionOrdinalsForDb(db, sessionId)) === "warm") return true;
        }
        return false;
    };
    try {
        const ready = await Promise.race([
            prepare(),
            new Promise<false>((resolve) => {
                timer = setTimeout(() => resolve(false), 250);
            }),
        ]);
        if (!ready) {
            sessionLog(
                sessionId,
                "WARN canonical ordinal preparation unavailable within 250ms; exact reads must defer or retry",
            );
        }
        return ready;
    } finally {
        clearTimeout(timer);
    }
}

/**
 * Prime the active raw-message cache with a TAIL-ONLY read (only messages
 * at/after the last compartment boundary), so subsequent bounded reads inside
 * that interval reuse it instead of reading the whole session.
 *
 * This is the O(tail) path: the compartment-trigger boundary resolution is
 * offset-forward only (its candidate / suffix / range / head-cap / chunk-scan
 * reads never cross below `baseOrdinal+1`), and the absolute message count it
 * needs is recovered from the tail reader (`baseOrdinal + tail`), NOT from
 * counting pre-boundary rows. On a months-long session the full read grows
 * O(session); this stays flat at the tail size.
 *
 * The cached array carries ABSOLUTE ordinals (`baseOrdinal+1 …`) so every
 * downstream absolute-ordinal computation matches the full read; the true total
 * is stashed in the parallel absolute-count cache for `.length`-style consumers.
 * A provider caller can limit the cached range without changing that count.
 *
 * No-op (returns false) when the active provider cannot page and count, no
 * OpenCode DB exists, the cache is already populated, or no usable boundary
 * anchor exists (e.g. no compartments, or the anchor message was deleted) — in
 * which case the caller falls through to the source read.
 */
export function primeTailRawMessageCache(args: {
    sessionId: string;
    lastCompartmentEnd: number;
    anchorMessageId: string | null;
    throughOrdinal?: number;
}): boolean {
    const { sessionId, lastCompartmentEnd, anchorMessageId, throughOrdinal } = args;
    if (!activeRawMessageCache) return false;
    if (activeRawMessageCache.has(sessionId)) return false;
    // Need a real boundary + anchor to read the tail; otherwise fall through to
    // the full read (correct for the no-compartment / #132 case).
    if (lastCompartmentEnd < 1 || !anchorMessageId) return false;

    const provider = currentProvider(sessionId);
    if (provider) {
        if (!provider.readMessagePage || !provider.getMessageCount) return false;
        const absoluteMessageCount = provider.getMessageCount();
        const coveredToOrdinal = Math.min(
            throughOrdinal ?? absoluteMessageCount,
            absoluteMessageCount,
        );
        const messages = readRawSessionMessageRangeFromSource(
            sessionId,
            lastCompartmentEnd,
            coveredToOrdinal,
            "anchored",
        );
        if (
            messages.find((message) => message.ordinal === lastCompartmentEnd)?.id !==
            anchorMessageId
        )
            return false;
        activeRawMessageCache.set(sessionId, {
            messages,
            coveredFromOrdinal: lastCompartmentEnd,
            coveredToOrdinal:
                throughOrdinal === undefined && lastCompartmentEnd === 1 ? null : coveredToOrdinal,
        });
        activeAbsoluteCountCache?.set(sessionId, absoluteMessageCount);
        return true;
    }

    if (throughOrdinal !== undefined || !openCodeDbExists()) return false;
    const result = withReadOnlySessionDb((db) =>
        readRawSessionTailFromDb(db, sessionId, lastCompartmentEnd, anchorMessageId),
    );
    if (!result) return false; // anchor not found → caller uses full read
    activeRawMessageCache.set(sessionId, {
        messages: result.messages,
        coveredFromOrdinal: lastCompartmentEnd,
        coveredToOrdinal: lastCompartmentEnd === 1 ? null : result.absoluteMessageCount,
    });
    activeAbsoluteCountCache?.set(sessionId, result.absoluteMessageCount);
    return true;
}

/**
 * Absolute session message count for the active scope. Returns the tail-prime's
 * stashed absolute count when a tail slice is cached; otherwise null, signalling
 * callers to use `readRawSessionMessages(sessionId).length` (whole-session
 * array) as before.
 */
export function getCachedAbsoluteMessageCount(sessionId: string): number | null {
    return activeAbsoluteCountCache?.get(sessionId) ?? null;
}

/**
 * Prime the active raw-message cache with an IN-MEMORY tail built from the
 * transform's `args.messages` — no opencode.db read at all. This is the hot-path
 * goal: the transform already receives the post-marker tail (the eligible
 * window) as parsed objects, so the boundary resolver can consume it directly.
 *
 * The caller supplies the already-converted absolute-ordinal `RawMessage[]` (via
 * `buildInMemoryTailRawMessages`) plus its absolute count. Same scope/lifecycle
 * rules as the other prime helpers: only inside a `withRawSessionMessageCache`
 * scope and a no-op if the cache is already populated for the session. The supplied
 * transform tail is authoritative even when the OpenCode 2 adapter has registered a
 * bounded provider; Pi callers do not supply this OpenCode-specific tail shape.
 *
 * Returns true when it primed the cache.
 */
export function primeInMemoryTailRawMessageCache(args: {
    sessionId: string;
    messages: RawMessage[];
    absoluteMessageCount: number;
}): boolean {
    const { sessionId, messages, absoluteMessageCount } = args;
    if (!activeRawMessageCache) return false;
    if (activeRawMessageCache.has(sessionId)) return false;
    const coveredFromOrdinal = messages[0]?.ordinal ?? absoluteMessageCount + 1;
    activeRawMessageCache.set(sessionId, {
        messages,
        coveredFromOrdinal,
        coveredToOrdinal: coveredFromOrdinal === 1 ? null : absoluteMessageCount,
    });
    activeAbsoluteCountCache?.set(sessionId, absoluteMessageCount);
    return true;
}

export function readRawSessionMessageOrdinalPage(
    sessionId: string,
    after: RawMessageOrdinalAnchor | null,
    limit: number,
): RawMessageOrdinalEntry[] {
    const provider = currentProvider(sessionId);
    if (provider?.readMessageOrdinalPage) return provider.readMessageOrdinalPage(after, limit);
    if (provider) {
        const rows = provider
            .readMessages()
            .map((message) => ({
                id: message.id,
                timeCreated: message.createdAt ?? message.ordinal,
                contributesOrdinal: true,
                hasValidInfo: true,
            }))
            .filter(
                (row) =>
                    !after ||
                    row.timeCreated > after.timeCreated ||
                    (row.timeCreated === after.timeCreated && row.id > after.id),
            )
            .sort(
                (left, right) =>
                    left.timeCreated - right.timeCreated || left.id.localeCompare(right.id),
            );
        return rows.slice(0, Math.max(1, Math.floor(limit)));
    }
    if (!openCodeDbExists()) return [];
    return withReadOnlySessionDb((db) =>
        readRawSessionMessageOrdinalPageFromDb(db, sessionId, after, limit),
    );
}

export function getRawSessionStoredMessageCount(sessionId: string): number {
    const provider = currentProvider(sessionId);
    if (provider?.getStoredMessageCount) return provider.getStoredMessageCount();
    if (provider) return provider.readMessages().length;
    if (!openCodeDbExists()) return 0;
    return withReadOnlySessionDb((db) => countStoredRawSessionMessagesFromDb(db, sessionId));
}

export function readRawSessionMessageIdOrdinalsForRange(
    sessionId: string,
    fromOrdinal: number,
    toOrdinal: number,
): Map<string, number> {
    const from = Math.max(1, Math.floor(fromOrdinal));
    const to = Math.floor(toOrdinal);
    if (to < from) return new Map();
    const provider = currentProvider(sessionId);
    if (provider?.readMessageIdOrdinalsForRange) {
        return provider.readMessageIdOrdinalsForRange(from, to);
    }
    if (!provider) {
        return !openCodeDbExists()
            ? new Map()
            : withReadOnlySessionDb((db) =>
                  readRawSessionMessageIdOrdinalsForRangeFromDb(db, sessionId, from, to),
              );
    }
    const all = provider?.readMessageIdOrdinals
        ? provider.readMessageIdOrdinals()
        : new Map(
              (provider.readMessageOutline?.() ?? provider.readMessages()).map((message) => [
                  message.id,
                  message.ordinal,
              ]),
          );
    return new Map([...all].filter(([, ordinal]) => ordinal >= from && ordinal <= to));
}

export function readRawSessionMessageIdOrdinals(sessionId: string): Map<string, number> {
    const count = getRawSessionMessageOrdinalCount(sessionId);
    return readRawSessionMessageIdOrdinalsForRange(sessionId, 1, count);
}

export function readRawSessionMessagePartsById(
    sessionId: string,
    messageId: string,
    onQuery?: () => void,
): RawMessageParts | null {
    const provider = currentProvider(sessionId);
    if (provider?.readMessagePartsById) return provider.readMessagePartsById(messageId);
    if (provider?.readMessageById) return provider.readMessageById(messageId);
    if (provider) {
        return provider.readMessages().find((message) => message.id === messageId) ?? null;
    }
    if (!openCodeDbExists()) return null;
    return withReadOnlySessionDb((db) =>
        readRawSessionMessagePartsByIdFromDb(db, sessionId, messageId, onQuery),
    );
}

/**
 * The facts compartment boundary resolution needs about each id (see
 * RawBoundaryEndpoint), read from the OpenCode store in a bounded batch. Returns null when a raw-message provider
 * serves the session; the caller then uses the provider-aware readers above.
 */
export function readRawSessionBoundaryEndpoints(
    sessionId: string,
    ids: readonly string[],
    blockIds: readonly string[],
): Map<string, RawBoundaryEndpoint | null> | null {
    if (currentProvider(sessionId)) return null;
    if (!openCodeDbExists()) return new Map(ids.map((id) => [id, null]));
    return withReadOnlySessionDb((db) =>
        readRawSessionBoundaryEndpointsFromDb(db, sessionId, ids, blockIds),
    );
}

export function hasRawSessionMessageById(sessionId: string, messageId: string): boolean {
    const provider = currentProvider(sessionId);
    if (provider?.hasMessageById) return provider.hasMessageById(messageId);
    if (!provider)
        return (
            openCodeDbExists() &&
            withReadOnlySessionDb((db) => hasRawSessionMessageByIdFromDb(db, sessionId, messageId))
        );
    return readRawSessionMessageById(sessionId, messageId) !== null;
}

export function readRawSessionMessageOrdinalById(
    sessionId: string,
    messageId: string,
): number | null {
    const provider = currentProvider(sessionId);
    if (provider?.readMessageOrdinalById) {
        return provider.readMessageOrdinalById(messageId);
    }
    if (provider?.readMessageIdOrdinals) {
        return provider.readMessageIdOrdinals().get(messageId) ?? null;
    }
    if (provider?.readMessageOrdinalPage) {
        let after: RawMessageOrdinalAnchor | null = null;
        let ordinal = 0;
        while (true) {
            const page = provider.readMessageOrdinalPage(after, 500);
            if (page.length === 0) return null;
            for (const entry of page) {
                if (entry.contributesOrdinal) ordinal += 1;
                if (entry.id === messageId) return entry.contributesOrdinal ? ordinal : null;
            }
            const last = page.at(-1);
            if (!last || page.length < 500) return null;
            after = { timeCreated: last.timeCreated, id: last.id };
        }
    }
    if (provider?.readMessageOutline) {
        return (
            provider.readMessageOutline().find((message) => message.id === messageId)?.ordinal ??
            null
        );
    }
    if (provider?.readMessageById) {
        return provider.readMessageById(messageId)?.ordinal ?? null;
    }
    if (provider) {
        return provider.readMessages().find((message) => message.id === messageId)?.ordinal ?? null;
    }
    if (!openCodeDbExists()) return null;
    return withReadOnlySessionDb((db) =>
        readRawSessionMessageOrdinalByIdFromDb(db, sessionId, messageId),
    );
}

/** The newest stored compartment boundary a historian chunk continues from. */
export interface HistorianChunkStartBoundary {
    endMessage: number;
    endMessageId?: string | null;
    endBlockIndex?: number | null;
}

/**
 * Where the next historian chunk starts. On OpenCode 1, read straight from
 * its store file, it is the message after the newest compartment's end id,
 * resolved through the canonical read, so a stored `endMessage` that drifted
 * below its id can neither skip nor repeat a message. Every other case keeps
 * the stored number: provider sessions (see below), and an end id no longer
 * in the history (a revert retired or rewrote it), where there is no position
 * to resolve and the host's boundary repair decides what survives. A compartment whose end
 * carries a block index (written by the Rust historian) also continues at
 * the next message, as the stored-number start always did: a TypeScript
 * summary starting inside that message would carry no block index, and the
 * uncovered-end rule (`getUncoveredCompartmentEndsThrough`) would then treat
 * the earlier end as uncovered for good and stop history trimming there.
 */
export function resolveHistorianChunkStart(
    sessionId: string,
    newest: HistorianChunkStartBoundary | null | undefined,
): number {
    if (!newest) return 1;
    const fallback = newest.endMessage + 1;
    // Only OpenCode 1's store-file count can drift behind a late-saved row.
    // Provider sessions (OpenCode 2, Pi) number messages in their own
    // coordinates, and Pi's carry a persisted alignment offset that an id
    // lookup would ignore, so they keep the stored-number start.
    if (hasRawMessageProvider(sessionId)) return fallback;
    const endId = newest.endMessageId;
    if (typeof endId !== "string" || endId.length === 0) return fallback;
    const ordinal = readRawSessionMessageOrdinalById(sessionId, endId);
    if (typeof ordinal !== "number" || !Number.isFinite(ordinal) || ordinal < 1) return fallback;
    return ordinal + 1;
}

/** Store positions order persisted rows; raw ordinals number only messages selected for compression. */
function readRawSessionMessageOrderPosition(sessionId: string, messageId: string): number | null {
    const provider = currentProvider(sessionId);
    if (provider) {
        return provider.readMessageOrderById
            ? provider.readMessageOrderById(messageId)
            : (provider.readMessageOrdinalById?.(messageId) ?? null);
    }
    return readRawSessionMessageOrdinalById(sessionId, messageId);
}

/**
 * Compare two messages' positions in the session's persisted order without
 * reading the rest of the session: negative when `leftId` comes first, positive
 * when it comes after, 0 when they are the same row, null when either row is
 * unknown here.
 *
 * OpenCode 1 uses (time_created, id), with two primary-key lookups. Other host
 * readers supply their persisted ordering key: OpenCode 2 uses session_message.seq,
 * which also places directory-change notices omitted from raw-message numbering.
 * Readers without a separate ordering key use direct message-number lookups;
 * unavailable positions answer null rather than loading the whole history.
 */
export function compareRawSessionMessageOrder(
    sessionId: string,
    leftId: string,
    rightId: string,
): number | null {
    const provider = currentProvider(sessionId);
    if (provider) {
        if (!provider.readMessageOrderById && !provider.readMessageOrdinalById) return null;
        const left = readRawSessionMessageOrderPosition(sessionId, leftId);
        const right = readRawSessionMessageOrderPosition(sessionId, rightId);
        return left === null || right === null ? null : left - right;
    }
    if (!openCodeDbExists()) return null;
    return withReadOnlySessionDb((db) => {
        const lookup = db.prepare(
            "SELECT time_created, id FROM message WHERE session_id = ? AND id = ? LIMIT 1",
        );
        const left = lookup.get(sessionId, leftId) as
            | { time_created: unknown; id: unknown }
            | null
            | undefined;
        const right = lookup.get(sessionId, rightId) as
            | { time_created: unknown; id: unknown }
            | null
            | undefined;
        if (
            typeof left?.time_created !== "number" ||
            typeof right?.time_created !== "number" ||
            typeof left.id !== "string" ||
            typeof right.id !== "string"
        ) {
            return null;
        }
        if (left.time_created !== right.time_created) {
            return left.time_created - right.time_created;
        }
        return left.id < right.id ? -1 : left.id > right.id ? 1 : 0;
    });
}

export function readRawSessionMessageById(sessionId: string, messageId: string): RawMessage | null {
    const provider = currentProvider(sessionId);
    if (provider?.readMessageById) {
        return provider.readMessageById(messageId);
    }
    if (provider) {
        return provider.readMessages().find((message) => message.id === messageId) ?? null;
    }
    if (!openCodeDbExists()) return null;
    return withReadOnlySessionDb((db) => readRawSessionMessageByIdFromDb(db, sessionId, messageId));
}
readRawSessionMessageById.prepare = prepareRawSessionOrdinals;
readRawSessionMessageById.readBefore = readRawSessionMessagesBefore;

function readRawSessionMessagesFromSource(sessionId: string): RawMessage[] {
    const provider = currentProvider(sessionId);
    if (provider) return measureTriggerRead(sessionId, "full", () => provider.readMessages());
    // No provider: fall back to OpenCode's session DB — but only if it exists.
    // A Pi-only install has no opencode.db, and a Pi transform whose provider
    // was unregistered out-of-band (e.g. session cleared while an async
    // historian is mid-flight) must not crash the post-commit drop-queue with
    // `unable to open database file`. No source → no raw messages.
    if (!openCodeDbExists()) return [];
    return withReadOnlySessionDb((db) => readRawSessionMessagesFromDb(db, sessionId));
}

export function getRawSessionMessageCount(sessionId: string): number {
    const provider = currentProvider(sessionId);
    if (provider) {
        if (provider.getMessageCount) return provider.getMessageCount();
        const messages = provider.readMessages();
        return messages.reduce(
            (maximum, message) => Math.max(maximum, message.ordinal),
            messages.length,
        );
    }
    if (!openCodeDbExists()) return 0;
    return withReadOnlySessionDb((db) => getRawSessionMessageCountFromDb(db, sessionId));
}

/**
 * Raw-session keys observed through a compartment boundary. Message and file
 * content IDs are session-unique. Tool observations retain both call ID and the
 * FIFO-paired invocation owner so reused call IDs remain distinct.
 */
export interface RawSessionTagKeys {
    messageFileKeys: Set<string>;
    toolObservations: Map<string, Set<string>>;
}

export interface RawSessionTagKeyReadOptions {
    db?: Database;
    pageSize?: number;
    /** First raw ordinal whose tags can become newly compartmentalized. */
    fromMessageIndex?: number;
    /**
     * Read the content of these ordinals only. `outline` lists every message of
     * the walk in order, so tool owners are still placed by the times of the
     * messages left out.
     */
    selection?: { outline: readonly RawMessageOutline[]; ordinals: ReadonlySet<number> };
    yieldToEventLoop?: () => Promise<void>;
    onMessage?: (message: RawMessage) => void;
}

export const RAW_SESSION_TAG_KEY_PAGE_SIZE = 32;

function yieldRawSessionTagKeyPage(): Promise<void> {
    return new Promise((resolve) => {
        const immediate = (globalThis as { setImmediate?: (callback: () => void) => unknown })
            .setImmediate;
        if (typeof immediate === "function") {
            immediate(resolve);
            return;
        }
        setTimeout(resolve, 0);
    });
}

export async function getRawSessionTagKeysThrough(
    sessionId: string,
    upToMessageIndex: number,
    options: RawSessionTagKeyReadOptions = {},
): Promise<RawSessionTagKeys> {
    const messageFileKeys = new Set<string>();
    const toolObservations = new Map<string, Set<string>>();
    const unpairedInvocations = new Map<string, string[]>();
    const candidateOwnersByCallId = new Map<string, string[]>();
    const messageTimesById = new Map<string, number | null>();
    const finalWatermark = Number.isFinite(upToMessageIndex)
        ? Math.max(0, Math.floor(upToMessageIndex))
        : getRawSessionMessageOrdinalCount(sessionId);
    const pageSize = Number.isFinite(options.pageSize)
        ? Math.max(1, Math.floor(options.pageSize ?? RAW_SESSION_TAG_KEY_PAGE_SIZE))
        : RAW_SESSION_TAG_KEY_PAGE_SIZE;
    const yieldToEventLoop = options.yieldToEventLoop ?? yieldRawSessionTagKeyPage;

    const nearestPersistedOwner = (callId: string, currentMessageId: string): string | null => {
        if (!options.db) return null;
        let candidates = candidateOwnersByCallId.get(callId);
        if (!candidates) {
            candidates = getCandidateToolOwners(options.db, sessionId, callId);
            candidateOwnersByCallId.set(callId, candidates);
        }
        if (candidates.length === 0) return null;

        const ids = [...candidates, currentMessageId];
        const unresolved = ids.filter((id) => !messageTimesById.has(id));
        if (unresolved.length > 0) {
            const resolved = getMessageTimesFromOpenCodeDb(sessionId, unresolved);
            for (const id of unresolved) {
                messageTimesById.set(id, resolved.get(id) ?? null);
            }
        }
        const times = new Map<string, number>();
        for (const id of ids) {
            const time = messageTimesById.get(id);
            if (typeof time === "number") times.set(id, time);
        }
        return pickNearestPriorOwner(candidates, currentMessageId, times);
    };

    const firstOrdinal = Number.isFinite(options.fromMessageIndex)
        ? Math.max(1, Math.floor(options.fromMessageIndex ?? 1))
        : 1;
    const walk = async (from: number, through: number): Promise<void> => {
        let afterOrdinal = from - 1;
        let after: RawMessageOrdinalAnchor | undefined;
        while (afterOrdinal < through) {
            const messages = readRawSessionMessages.readPage(
                sessionId,
                afterOrdinal,
                pageSize,
                through,
                after,
            );
            if (messages.length === 0) break;

            let nextOrdinal = afterOrdinal;
            for (const message of messages) {
                if (message.ordinal <= afterOrdinal || message.ordinal > through) continue;
                nextOrdinal = Math.max(nextOrdinal, message.ordinal);
                options.onMessage?.(message);
                messageTimesById.set(
                    message.id,
                    typeof message.createdAt === "number" ? message.createdAt : null,
                );

                for (const [partIndex, part] of message.parts.entries()) {
                    if (isTextPart(part)) {
                        messageFileKeys.add(`${message.id}:p${partIndex}`);
                        continue;
                    }
                    if (isFilePart(part)) {
                        messageFileKeys.add(`${message.id}:file${partIndex}`);
                        continue;
                    }

                    const observation = extractToolCallObservation(part);
                    if (!observation) continue;

                    let ownerMessageId: string;
                    if (observation.kind === "invocation") {
                        ownerMessageId = message.id;
                        const queue = unpairedInvocations.get(observation.callId) ?? [];
                        queue.push(message.id);
                        unpairedInvocations.set(observation.callId, queue);
                    } else {
                        const queue = unpairedInvocations.get(observation.callId);
                        const pairedOwner = queue?.shift();
                        if (queue?.length === 0) unpairedInvocations.delete(observation.callId);
                        ownerMessageId =
                            pairedOwner ??
                            nearestPersistedOwner(observation.callId, message.id) ??
                            message.id;
                    }
                    const owners = toolObservations.get(observation.callId) ?? new Set<string>();
                    owners.add(ownerMessageId);
                    toolObservations.set(observation.callId, owners);
                }
            }

            if (nextOrdinal <= afterOrdinal) break;
            afterOrdinal = nextOrdinal;
            const last = messages.at(-1);
            after = last ? { timeCreated: last.createdAt ?? 0, id: last.id } : undefined;
            if (afterOrdinal < through) await yieldToEventLoop();
        }
    };

    if (!options.selection) {
        await walk(firstOrdinal, finalWatermark);
        return { messageFileKeys, toolObservations };
    }
    const { outline, ordinals } = options.selection;
    let run: { from: number; through: number } | undefined;
    for (const row of outline) {
        if (row.ordinal < firstOrdinal || row.ordinal > finalWatermark) continue;
        if (ordinals.has(row.ordinal)) {
            run = { from: run?.from ?? row.ordinal, through: row.ordinal };
            continue;
        }
        if (run) {
            await walk(run.from, run.through);
            await yieldToEventLoop();
            run = undefined;
        }
        messageTimesById.set(row.id, row.createdAt ?? null);
    }
    if (run) await walk(run.from, run.through);
    return { messageFileKeys, toolObservations };
}

const PROTECTED_TAIL_USER_TURNS = 5;

export function getLegacyProtectedTailStartOrdinal(sessionId: string): number {
    const count = getRawSessionMessageOrdinalCount(sessionId);
    const userOrdinals: number[] = [];
    let toOrdinal = count;
    while (toOrdinal >= 1 && userOrdinals.length < PROTECTED_TAIL_USER_TURNS) {
        const fromOrdinal = Math.max(1, toOrdinal - RAW_MESSAGE_RANGE_PAGE_SIZE + 1);
        const messages = readRawSessionMessageRange(sessionId, fromOrdinal, toOrdinal);
        for (let index = messages.length - 1; index >= 0; index--) {
            const message = messages[index];
            if (message?.role === "user" && hasMeaningfulUserText(message.parts)) {
                userOrdinals.push(message.ordinal);
                if (userOrdinals.length === PROTECTED_TAIL_USER_TURNS) break;
            }
        }
        toOrdinal = fromOrdinal - 1;
    }
    return userOrdinals.length < PROTECTED_TAIL_USER_TURNS
        ? 1
        : (userOrdinals[PROTECTED_TAIL_USER_TURNS - 1] ?? 1);
}

export function getProtectedTailStartOrdinal(sessionId: string): number {
    return getLegacyProtectedTailStartOrdinal(sessionId);
}

export function readSessionChunk(
    sessionId: string,
    tokenBudget: number,
    offset: number = 1,
    eligibleEndOrdinal?: number,
    options: {
        expandTools?: ToolExpansionMap;
        expand?: boolean;
        /**
         * OpenCode uses `true` to capture per-message digests for a streamed comparison:
         * it stores a tool call and its result in the same part. Pi and Oh My Pi use
         * `"rendered"` to capture the paired window because rendering their separate
         * call and result messages alone would miss the preview shown on the call.
         */
        captureInputDigests?: boolean | "rendered";
    } = {},
): SessionChunk {
    if (options.expand === false && options.captureInputDigests) {
        throw new Error("Historian input digests require tool expansion to be enabled");
    }
    // When a tail-only slice is primed, its length is not the absolute count.
    // Otherwise use the provider's SQL count and read only the chunk's eligible range.
    const totalMessageCount =
        getCachedAbsoluteMessageCount(sessionId) ?? getRawSessionMessageOrdinalCount(sessionId);
    const startOrdinal = Math.max(1, offset);
    const finalOrdinal =
        eligibleEndOrdinal === undefined
            ? totalMessageCount
            : Math.min(totalMessageCount, eligibleEndOrdinal - 1);
    // Include one predecessor so a tool invocation immediately before the start can
    // still be paired with a result inside the chunk.
    const messages = readRawSessionMessageRange(
        sessionId,
        Math.max(1, startOrdinal - 1),
        finalOrdinal,
    );
    const render =
        options.expand === false
            ? (message: RawMessage) => renderChunkMessage(message, undefined)
            : options.captureInputDigests === true
              ? (message: RawMessage) =>
                    renderChunkMessage(message, (part) => expandToolPart(part, options.expandTools))
              : expandedChunkRenderer(messages, options.expandTools);
    const completedToolArcs = buildToolArcs(messages).flatMap((arc) =>
        arc.resOrdinal === null ? [] : [{ start: arc.invOrdinal, end: arc.resOrdinal }],
    );
    const completedToolComponents: Array<{ start: number; end: number }> = [];
    for (const arc of completedToolArcs) {
        const component = completedToolComponents[completedToolComponents.length - 1];
        if (component && arc.start <= component.end)
            component.end = Math.max(component.end, arc.end);
        else completedToolComponents.push({ ...arc });
    }
    const lines: string[] = [];
    const lineMeta: SessionChunkLine[] = [];
    /**
     * Tool-only block ranges captured at flush time. After the main loop finishes
     * we merge adjacent ranges into contiguous `toolOnlyRanges` for the validator.
     */
    const flushedToolOnlyBlocks: Array<{ start: number; end: number }> = [];
    let totalTokens = 0;
    let messagesProcessed = 0;
    let lastOrdinal = startOrdinal - 1;
    let highestScannedOrdinal = startOrdinal - 1;
    let lastMessageId = "";
    let firstMessageId = "";
    let currentBlock: ChunkBlock | null = null;
    let pendingNoiseMeta: SessionChunkLine[] = [];
    let commitClusters = 0;
    let lastFlushedRole = "";
    let admittedOversizeComponentEnd: number | null = null;
    let currentBlockApproxTokens = 0;
    let formattedBudgetCrossed = false;
    let sourceCharacters = 0;
    const toolResultBoundaries: NonNullable<SessionChunk["toolResultBoundaries"]> = [];
    const inputDigests = options.captureInputDigests ? new Map<number, string>() : undefined;

    function pinComponentWhenFormattedBudgetCrosses(ordinal: number, appendedText: string): void {
        if (admittedOversizeComponentEnd !== null || formattedBudgetCrossed || !currentBlock)
            return;
        currentBlockApproxTokens +=
            estimateTokens(appendedText) + (currentBlock.parts.length > 1 ? 1 : 0);
        // Exact tokenization of a growing merged block is quadratic. Stay additive
        // until the block is close enough for its short ordinal/role prefix to matter.
        if (totalTokens + currentBlockApproxTokens + 64 <= tokenBudget) return;
        const previewTokens = totalTokens + estimateTokens(formatBlock(currentBlock));
        if (previewTokens <= tokenBudget) return;
        formattedBudgetCrossed = true;
        const component = completedToolComponents.find(
            (candidate) => candidate.start <= ordinal && candidate.end >= ordinal,
        );
        if (component) admittedOversizeComponentEnd = component.end;
    }

    function recordFilteredNoise(meta: SessionChunkLine): void {
        pendingNoiseMeta.push(meta);
        if (!currentBlock) {
            highestScannedOrdinal = Math.max(highestScannedOrdinal, meta.ordinal);
        }
    }

    function flushCurrentBlock(): boolean {
        if (!currentBlock) return true;
        const blockText = formatBlock(currentBlock);
        const blockTokens = estimateBlockTokens(blockText);
        if (totalTokens + blockTokens > tokenBudget && totalTokens > 0) {
            // A user message can interrupt a parallel tool batch. If the emitted
            // prefix contains an invocation, include its matching result before
            // stopping between formatted blocks, even when that exceeds the budget.
            const splitsCompletedArc = completedToolArcs.some(
                (arc) => arc.start <= lastOrdinal && arc.end > lastOrdinal,
            );
            if (!splitsCompletedArc) return false;
        }

        // Count commit clusters: an A block with commits after a non-A block (or first block) is a new cluster
        if (
            currentBlock.role === "A" &&
            currentBlock.commitHashes.length > 0 &&
            lastFlushedRole !== "A"
        ) {
            commitClusters++;
        }
        lastFlushedRole = currentBlock.role;

        if (!firstMessageId) firstMessageId = currentBlock.meta[0]?.messageId ?? "";
        lastOrdinal =
            currentBlock.meta[currentBlock.meta.length - 1]?.ordinal ?? currentBlock.endOrdinal;
        highestScannedOrdinal = Math.max(highestScannedOrdinal, lastOrdinal);
        lastMessageId = currentBlock.meta[currentBlock.meta.length - 1]?.messageId ?? "";
        messagesProcessed += currentBlock.meta.length;
        const lineStart = sourceCharacters + (lines.length > 0 ? 1 : 0);
        const renderedParts = currentBlock.parts.join(" / ");
        let partOffset = lineStart + (blockText.length - renderedParts.length);
        for (let index = 0; index < currentBlock.parts.length; index++) {
            const part = currentBlock.parts[index] ?? "";
            const partMeta = currentBlock.partMeta[index];
            if (partMeta && partMeta.toolResultBodyTokens > 0) {
                toolResultBoundaries.push({
                    ordinal: partMeta.ordinal,
                    sourceOffset: partOffset,
                    bodyTokens: partMeta.toolResultBodyTokens,
                });
            }
            partOffset += part.length + (index + 1 < currentBlock.parts.length ? 3 : 0);
        }
        lines.push(blockText);
        sourceCharacters = lineStart + blockText.length;
        lineMeta.push(...currentBlock.meta);
        totalTokens += blockTokens;

        // Record the flushed block's range if it was pure tool-only content.
        // Validator uses these ranges to absorb gaps of any size where historian
        // legitimately skipped tool-only noise.
        if (currentBlock.isToolOnly) {
            flushedToolOnlyBlocks.push({
                start: currentBlock.startOrdinal,
                end: currentBlock.endOrdinal,
            });
        }

        currentBlock = null;
        currentBlockApproxTokens = 0;
        return true;
    }

    for (const msg of messages) {
        if (eligibleEndOrdinal !== undefined && msg.ordinal >= eligibleEndOrdinal) break;
        if (admittedOversizeComponentEnd !== null && msg.ordinal > admittedOversizeComponentEnd) {
            break;
        }
        if (msg.ordinal < startOrdinal) continue;

        const commitHashes = rawCommitHashes(msg.parts);
        const meta: SessionChunkLine = {
            ordinal: msg.ordinal,
            messageId: msg.id,
        };
        // Provenance belongs to validation, not the serialized chunk or prompt.
        Object.defineProperty(meta, "commitHashes", { value: commitHashes });
        if (isHostUnservedRow(msg)) markHostUnservedRow(meta);

        const rendered = render(msg);
        if (inputDigests) inputDigests.set(msg.ordinal, hashChunkMessage(msg, rendered));
        if (!rendered) {
            recordFilteredNoise(meta);
            continue;
        }
        const { role, text, commitHashes: renderedHashes, hasNarrative } = rendered;

        if (currentBlock && currentBlock.role === role) {
            currentBlock.endOrdinal = msg.ordinal;
            currentBlock.parts.push(text);
            currentBlock.partMeta.push({
                ordinal: msg.ordinal,
                toolResultBodyTokens: extractToolResultBodyTokens(msg.parts),
            });
            currentBlock.meta.push(...pendingNoiseMeta, meta);
            currentBlock.commitHashes = mergeCommitHashes(
                currentBlock.commitHashes,
                renderedHashes,
            );
            // Once any message in the merged block contributes narrative, the block is
            // no longer tool-only.
            if (hasNarrative) currentBlock.isToolOnly = false;
            pendingNoiseMeta = [];
            pinComponentWhenFormattedBudgetCrosses(msg.ordinal, text);
            continue;
        }

        if (!flushCurrentBlock()) break;

        currentBlock = {
            role,
            startOrdinal: pendingNoiseMeta[0]?.ordinal ?? msg.ordinal,
            endOrdinal: msg.ordinal,
            parts: [text],
            partMeta: [
                {
                    ordinal: msg.ordinal,
                    toolResultBodyTokens: extractToolResultBodyTokens(msg.parts),
                },
            ],
            meta: [...pendingNoiseMeta, meta],
            commitHashes: [...renderedHashes],
            isToolOnly: !hasNarrative,
        };
        pendingNoiseMeta = [];
        pinComponentWhenFormattedBudgetCrosses(msg.ordinal, text);
    }

    if (flushCurrentBlock() && pendingNoiseMeta.length > 0) {
        // Filtering removes duplicate results and other non-narrative rows from
        // the text, not from raw coverage. Only absorb them after the preceding
        // block is admitted; otherwise they would skip budget-rejected content.
        const lastNoise = pendingNoiseMeta[pendingNoiseMeta.length - 1];
        if (messagesProcessed > 0 && lastNoise) {
            lineMeta.push(...pendingNoiseMeta);
            messagesProcessed += pendingNoiseMeta.length;
            lastOrdinal = lastNoise.ordinal;
            lastMessageId = lastNoise.messageId;
            pendingNoiseMeta = [];
        }
        highestScannedOrdinal = Math.max(
            highestScannedOrdinal,
            pendingNoiseMeta[pendingNoiseMeta.length - 1]?.ordinal ?? highestScannedOrdinal,
        );
    }

    // Merge adjacent tool-only block ranges into contiguous ranges. Adjacent
    // means `next.start === prev.end + 1` — a pure tool chain spread across
    // multiple successive flushed blocks becomes one merged range so validation
    // can absorb the full gap in a single heal check.
    const toolOnlyRanges: Array<{ start: number; end: number }> = [];
    for (const range of flushedToolOnlyBlocks) {
        const last = toolOnlyRanges[toolOnlyRanges.length - 1];
        if (last && range.start === last.end + 1) {
            last.end = range.end;
        } else {
            toolOnlyRanges.push({ start: range.start, end: range.end });
        }
    }

    const text = lines.join("\n");
    const oversizeAtomicUnit =
        estimateBlockTokens(text) > tokenBudget &&
        completedToolArcs.some((arc) => arc.start <= lastOrdinal && arc.end >= startOrdinal);
    if (inputDigests) {
        for (const ordinal of inputDigests.keys()) {
            if (ordinal > lastOrdinal) inputDigests.delete(ordinal);
        }
    }

    return {
        startIndex: startOrdinal,
        endIndex: lastOrdinal,
        startMessageId: firstMessageId,
        endMessageId: lastMessageId,
        messageCount: messagesProcessed,
        tokenEstimate: totalTokens,
        ...(oversizeAtomicUnit ? { oversizeAtomicUnit: true } : {}),
        hasMore:
            Math.max(lastOrdinal, highestScannedOrdinal) <
            (eligibleEndOrdinal !== undefined
                ? Math.min(eligibleEndOrdinal - 1, totalMessageCount)
                : totalMessageCount),
        text,
        lines: lineMeta,
        ...(inputDigests ? { inputDigests } : {}),
        ...(messagesProcessed === 0 && text.length === 0
            ? { filteredNoiseLines: pendingNoiseMeta }
            : {}),
        commitClusterCount: commitClusters,
        toolOnlyRanges,
        completedToolArcs,
        toolResultBoundaries,
    };
}

export function getRawSessionMessageIdsThrough(sessionId: string, endOrdinal: number): string[] {
    if (endOrdinal < 1) return [];
    return [...readRawSessionMessageIdOrdinalsForRange(sessionId, 1, endOrdinal).entries()]
        .sort((left, right) => left[1] - right[1])
        .map(([id]) => id);
}

export function readRawSessionSeedTail(
    sessionId: string,
    boundaryId: string | null,
    onQuery?: () => void,
): Map<string, RawMessage> {
    const provider = currentProvider(sessionId);
    if (provider) {
        const boundaryOrdinal =
            boundaryId === null ? 1 : readRawSessionMessageOrdinalById(sessionId, boundaryId);
        if (boundaryOrdinal === null)
            throw new Error("state_sync materialized boundary is missing from raw provider");
        const messages = readRawSessionMessageRange(
            sessionId,
            boundaryOrdinal,
            getRawSessionMessageOrdinalCount(sessionId),
        );
        return new Map(messages.map((message) => [message.id, message]));
    }
    if (!openCodeDbExists()) {
        if (boundaryId !== null)
            throw new Error("state_sync raw storage is unavailable for materialized boundary");
        return new Map();
    }
    return withReadOnlySessionDb((db) => {
        onQuery?.();
        return readRawSeedTailFromDb(db, sessionId, boundaryId);
    });
}
