import { readSessionMetaCollection } from "../../plugin/src/features/magic-context/storage-session-collections";
/**
 * Pi-side `<session-history>` injection — mirrors OpenCode's
 * `prepareCompartmentInjection` + `renderCompartmentInjection`
 * (packages/plugin/src/hooks/magic-context/inject-compartments.ts).
 *
 * Pi differences:
 *   - Pi messages have `content: string | (TextContent | ImageContent)[]`,
 *     not OpenCode's `parts: unknown[]`. We project Pi messages into a
 *     minimal MessageLike-shaped view so the shared
 *     `prepareCompartmentInjection` can do its DB read + cache lookup +
 *     boundary trim. The actual render writes back to Pi shape.
 *   - Pi messages don't have a stable per-message id at the AgentMessage
 *     layer. We synthesize one using the same `pi-msg-${index}-${ts}-${role}`
 *     scheme `transcript-pi.ts` uses, so the boundary-trim cutoff comparison
 *     stays consistent across passes.
 *
 * Cache safety:
 *   - `prepareCompartmentInjection` honors its own injection cache. On
 *     defer passes (`isCacheBusting=false`) the cached prepared block is
 *     replayed, the boundary trim is re-applied, and we just re-write the
 *     cached block after the leading system entries. Provider prompt cache stays stable.
 *   - On cache-busting passes (historian/compressor publish, /ctx-flush)
 *     the cache is rebuilt and the new block is written. Caller is
 *     responsible for setting `isCacheBusting` correctly via the shared
 *     historyRefreshSessions signal.
 */

import { MEMORY_MURAL_BLOCK } from "@magic-context/core/agents/magic-context-prompt";
import {
	CACHED_TRIM_PARTIAL_SQL,
	cachedHistoryCoversLatestCompartment,
} from "@magic-context/core/features/magic-context/compartment-storage";
import { maxAgentFragmentId } from "@magic-context/core/features/magic-context/memory/agent-fragments";
import {
	type AppliedProjection,
	readAppliedProjection,
	readMemoryRevisions,
	writeHardProjection,
	writeSoftProjection,
} from "@magic-context/core/features/magic-context/memory/applied-projection";
import {
	getMaxMemoryIdForProjects,
	getMemoriesByProject,
	getMemoriesByProjects,
} from "@magic-context/core/features/magic-context/memory/storage-memory";
import type { Memory } from "@magic-context/core/features/magic-context/memory/types";
import { resolveMuralWire } from "@magic-context/core/features/magic-context/mural/render-trigger";
import {
	type MuralPool,
	type MuralWireOptions,
	readMuralPool,
} from "@magic-context/core/features/magic-context/mural/resolve-mural";
import { isNoContentCompartment } from "@magic-context/core/features/magic-context/no-content-compartment";
import {
	type ContextDatabase,
	clearCachedM0M1,
	escapeXmlAttr,
	escapeXmlContent,
	GLOBAL_USER_PROFILE_PROJECT_PATH,
	getCompartments,
	getMaxM0MutationId,
	getMaxMemoryMutationId,
	getMaxMemoryMutationIdForProjects,
	getMemoryMutationsForRender,
	getMemoryMutationsForRenderByProjects,
	getOrCreateSessionMeta,
	getProjectState,
	persistCachedM0,
	queueAutoSearchHintDecisionRetirement,
	readProjectDocsCanonical,
} from "@magic-context/core/features/magic-context/storage";
import { readSessionMeta } from "@magic-context/core/features/magic-context/storage-meta-session";
import {
	sessionRenderCacheSelect,
	writeSessionRenderCache,
} from "@magic-context/core/features/magic-context/storage-session-cache";
import { sessionPayloadStatement } from "@magic-context/core/features/magic-context/storage-session-collection-state";
import {
	sessionMetaCollectionSelect,
	writeSessionMetaCollection,
} from "@magic-context/core/features/magic-context/storage-session-collections";
import {
	raiseForHeadWrite,
	readStoredHead,
} from "@magic-context/core/features/magic-context/storage-unserved-rewrite";
import {
	getActiveUserMemories,
	type UserMemory,
} from "@magic-context/core/features/magic-context/user-memory/storage-user-memory";
import {
	computeWorkspaceEpochFingerprint,
	expandWorkspaceIdentitySetWithAliases,
	resolveWorkspaceIdentitySet,
	resolveWorkspaceShareCategories,
	sourceNameForMemory,
} from "@magic-context/core/features/magic-context/workspaces";
import {
	COMPARTMENT_RENDER_EPOCH,
	decodeCachedM0UpgradeIdentity,
	encodeCachedM0UpgradeIdentity,
	MEMORY_RENDER_FORMAT_EPOCH,
	readCachedM0MemoryIds,
	renderBudgetIdentityChanged,
	renderedBudgetShrinkReason,
	renderedBudgetSnapshot,
	withCachedM0MemoryIds,
} from "@magic-context/core/hooks/magic-context/compartment-render-epoch";
import {
	DEFAULT_HISTORY_BUDGET_TOKENS,
	extractM0Block,
	renderCompartmentAtTier,
	renderDecayedCompartments,
} from "@magic-context/core/hooks/magic-context/decay-render";
import { historyLocalBudget } from "@magic-context/core/hooks/magic-context/decision-calibration";
import {
	composeSoftMemoryUpdates,
	DEFAULT_MEMORY_BUDGET_TOKENS,
	DEFAULT_USER_PROFILE_BUDGET_TOKENS,
	type HardMemoryBlock,
	legacyProjectionFromCachedM1,
	type MemoryRenderOptions,
	memoryUpdatesLines,
	parseHardMemoryBlock,
	renderMemoryBlockV2,
	renderMemoryUpdatesFromLines,
	serializeHardMemoryBlock,
	stripMemoryMuralBlock,
	trimMemoriesToBudgetV2,
	trimUserMemoriesToBudget,
	trimWorkspaceMemoriesToBudgetV2,
	type WorkspaceRenderContext,
} from "@magic-context/core/hooks/magic-context/inject-compartments";
import {
	hasRawMessageProvider,
	readRawSessionMessages,
} from "@magic-context/core/hooks/magic-context/read-session-chunk";
import { estimateTokens } from "@magic-context/core/hooks/magic-context/read-session-formatting";
import {
	projectCompartmentScores,
	readAppliedScoreWatermark,
} from "@magic-context/core/hooks/magic-context/score-projection";
import { renderUserProfileContent } from "@magic-context/core/hooks/magic-context/user-profile-render";
import { piModelRefToCanonical } from "@magic-context/core/shared/harness-provider-map";
import { sessionLog as logSession } from "@magic-context/core/shared/logger";
import { isSqliteTransactionOpen } from "@magic-context/core/shared/sqlite";
import {
	logSlowWriteTransaction,
	WriteTransactionSteps,
} from "@magic-context/core/shared/write-transaction-timing";
import { planPiHistoryCut } from "./pi-history-cut";
import { resolvePiStableId, SYNTH_USER_ID_PREFIX } from "./read-session-pi";
import {
	isPiSystemEntry,
	type PiSystemEntry,
	placePiInitialSystemAtHead,
} from "./system-entry-pi";

/**
 * Pi message shapes — kept structurally compatible with
 * `@earendil-works/pi-coding-agent`'s `AgentMessage` union. Same minimal
 * subset transcript-pi.ts uses.
 */
type PiTextContent = { type: "text"; text: string; textSignature?: string };
type PiImageContent = { type: "image"; data: string; mimeType: string };
type PiUserMessage = {
	role: "user";
	content: string | (PiTextContent | PiImageContent)[];
	timestamp?: number;
};
type PiAssistantMessage = {
	role: "assistant";
	content: unknown[];
	timestamp?: number;
};
type PiToolResultMessage = {
	role: "toolResult";
	content: unknown[];
	timestamp?: number;
};
type PiAgentMessage =
	| PiUserMessage
	| PiAssistantMessage
	| PiToolResultMessage
	| PiSystemEntry;

/** Resolve a live Pi message to the stable ID stored with its compartment boundary. */
function resolveStableId(
	msg: PiAgentMessage,
	index: number,
	entryIds: readonly (string | undefined)[] | undefined,
): string {
	return resolvePiStableId(msg, index, entryIds) ?? "";
}

/**
 * Mutate `piMessages` in place: remove non-system messages whose synthesized
 * id appears at or before the cutoff. Preserve all system entries, the prompt
 * of a turn the boundary ends inside (pi-history-cut.ts), and the tail. A
 * boundary missing from the array is
 * placed by branch position (placeCutByBranchPosition) and cut the same way.
 *
 * Mirrors the `messages.splice(0, cutoffIndex+1)` behavior the shared
 * `prepareCompartmentInjection` does on its (OpenCode) MessageLike[].
 *
 * # Synthetic-user (folded toolResult) cutoffs
 *
 * A compartment's `endMessageId` comes from `convertEntriesToRawMessages`,
 * which folds a run of `toolResult` entries into a synthetic-user RawMessage
 * with id `${SYNTH_USER_ID_PREFIX}<firstFoldedToolResultEntryId>`. The LIVE Pi
 * message array does NOT contain that synthetic id — folding is a historian-
 * chunking artifact only; the underlying toolResult messages are present as
 * real entries. So a raw `resolveStableId(msg) === cutoffMessageId` comparison
 * can never match a synth-user cutoff, `cutoffIndex` stays -1, and the
 * summarized prefix is never trimmed → duplicate content + overflow in
 * tool-heavy sessions. When the cutoff is synthetic, strip the prefix and match
 * against the underlying real toolResult entry id instead (the suffix is, by
 * construction, the real entry id of the first folded toolResult, which IS a
 * visible message). Trimming through that toolResult covers the whole folded
 * run because the bidirectional orphan sweep below removes the rest of the run.
 *
 * Returns the count of messages removed — used for log parity.
 */
function trimPiMessagesToBoundary(
	piMessages: PiAgentMessage[],
	entryIds: readonly (string | undefined)[] | undefined,
	cutoffMessageId: string,
	trimMutableEntryIds = false,
	sessionId?: string,
	preserveBoundary = false,
	retireDecisions?: (messageIds: ReadonlySet<string>) => void,
): number {
	// Pi tool calls and results occupy separate entries. If only part of the
	// boundary message was summarized, keep the prefix: removing an earlier call
	// could make orphan cleanup also delete its still-needed result.
	if (cutoffMessageId.length === 0 || preserveBoundary) return 0;
	// Resolve a synthetic-user (folded toolResult) cutoff to the real entry id
	// of the underlying toolResult, which is what the live message carries.
	const effectiveCutoffId = cutoffMessageId.startsWith(SYNTH_USER_ID_PREFIX)
		? cutoffMessageId.slice(SYNTH_USER_ID_PREFIX.length)
		: cutoffMessageId;
	if (effectiveCutoffId.length === 0) return 0;
	let cutoffIndex = -1;
	for (let i = 0; i < piMessages.length; i++) {
		const msg = piMessages[i];
		if (msg && resolveStableId(msg, i, entryIds) === effectiveCutoffId) {
			cutoffIndex = i;
			break;
		}
	}
	let promptReachesBoundary: ((eventIndex: number) => boolean) | undefined;
	if (cutoffIndex >= 0) {
		idCutBoundaryByMessages.set(piMessages, cutoffMessageId);
	} else if (
		sessionId &&
		piMessages.length > 0 &&
		hasRawMessageProvider(sessionId)
	) {
		// The active branch can still place a boundary omitted from event.messages.
		// Never infer that position from the shortened live-array indices.
		let placement: BranchCutPlacement;
		try {
			placement = placeCutByBranchPosition(
				piMessages,
				entryIds,
				cutoffMessageId,
				sessionId,
			);
		} catch (error) {
			placement = {
				placed: false,
				reason: `the branch could not be read (${error instanceof Error ? error.message : String(error)})`,
				firstUnplacedRole: "unknown",
			};
		}
		if (!placement.placed) {
			// An earlier trim of this same array (the early trim to the cached
			// boundary) already cut at this boundary by id, which is why the id is
			// gone now; nothing is missing from the request.
			if (idCutBoundaryByMessages.get(piMessages) !== cutoffMessageId)
				logUnplacedCut(
					sessionId,
					cutoffMessageId,
					piMessages.length,
					placement.reason,
					placement.firstUnplacedRole,
				);
			return 0;
		}
		cutoffIndex = placement.cutoffIndex;
		promptReachesBoundary = placement.promptReachesBoundary;
	}
	if (cutoffIndex < 0) return 0;

	// The same cut the Pi compaction marker uses for its first kept entry
	// (pi-history-cut.ts), so the marker never hides a message kept here.
	const preserved = piMessages
		.slice(0, cutoffIndex + 1)
		.filter((message) => isPiSystemEntry(message)).length;
	if (preserved > 0)
		logSession(
			sessionId ?? "unknown",
			`pi system entries preserved across fold: ${preserved}`,
		);
	const remove = planPiHistoryCut(
		piMessages,
		cutoffIndex,
		promptReachesBoundary,
	);

	const retiredIds = new Set<string>();
	if (retireDecisions) {
		for (const index of remove) {
			if (index > cutoffIndex) continue;
			const id = resolveStableId(piMessages[index], index, entryIds);
			if (id) retiredIds.add(id);
		}
	}
	const kept = piMessages.filter((_, index) => !remove.has(index));
	const removed = piMessages.length - kept.length;
	piMessages.splice(0, piMessages.length, ...kept);
	if (trimMutableEntryIds && Array.isArray(entryIds)) {
		const keptIds = entryIds.filter((_, index) => !remove.has(index));
		entryIds.splice(0, entryIds.length, ...keptIds);
	}
	// These IDs belong to the summarized prefix just removed, not to missing branch
	// entries or tool-pair cleanup beyond the boundary. Saved search hints (or no-hint
	// omissions) can go: restoring raw history before this summary boundary requires
	// a full rebuild of the cached request prefix, so a new hint adds no extra cache miss.
	retireDecisions?.(retiredIds);
	return removed;
}

type BranchCutPlacement =
	| {
			placed: true;
			/** Last event index whose branch position is at or before the boundary, or -1. */
			cutoffIndex: number;
			/**
			 * Whether no other user prompt lies on the branch between the event
			 * message at this index and the boundary.
			 */
			promptReachesBoundary: (eventIndex: number) => boolean;
	  }
	| {
			placed: false;
			/** Why the boundary could not be placed, worded to follow "and". */
			reason: string;
			/** Role of the first event message with no branch position, or "none". */
			firstUnplacedRole: string;
	  };

/**
 * Place a cut whose boundary message is not among the context event's
 * messages, using positions in the session's raw branch (the numbering the
 * summarizer recorded when it wrote the summary). The boundary is missing when Pi hides
 * it (a failed reply that a `context_edit` omits before Pi retries) or when its
 * entry id does not resolve.
 *
 * The cut point is the last event message whose branch position is at or
 * before the boundary. trimPiMessagesToBoundary then cuts exactly as it does for
 * a boundary it finds by id: every event message up to and including the cut
 * point goes, including messages with no branch position (a host compaction's
 * `compactionSummary`, branch summaries, custom messages, and tool results
 * folded into another raw message), and the same prompt stays kept.
 * Messages with no branch position after the cut point stay. So the early trim
 * to the cached boundary, the head's own trim and a later pass that cannot find
 * the boundary serve the same messages, and a boundary that one pass finds by id
 * and another cannot find keeps its bytes. Stopping at the first message with no
 * branch position would leave the whole summarized window, images included, on
 * the wire on every pass.
 *
 * Cache: only sessions whose boundary is missing from the event come here. One
 * that this fallback could not cut before sent its summarized window again on
 * every pass; the next pass that renders the history head cuts it, rewriting
 * the cached request once, and later passes replay that cut.
 */
function placeCutByBranchPosition(
	piMessages: readonly PiAgentMessage[],
	entryIds: readonly (string | undefined)[] | undefined,
	cutoffMessageId: string,
	sessionId: string,
): BranchCutPlacement {
	const branch = readRawSessionMessages(sessionId);
	const positions = new Map(
		branch.map((message, index) => [message.id, index]),
	);
	const eventPositions = new Map<number, number>();
	let firstUnplacedRole: string | undefined;
	let contentMessages = 0;
	for (const [index, message] of piMessages.entries()) {
		if (isPiSystemEntry(message)) continue;
		contentMessages++;
		const id = resolveStableId(message, index, entryIds);
		const position =
			positions.get(id) ?? positions.get(`${SYNTH_USER_ID_PREFIX}${id}`);
		if (position === undefined) firstUnplacedRole ??= String(message.role);
		else eventPositions.set(index, position);
	}
	const unplacedRole = firstUnplacedRole ?? "none";
	const boundaryPosition = positions.get(cutoffMessageId);
	if (boundaryPosition === undefined)
		return {
			placed: false,
			reason: "it is not on the active branch either",
			firstUnplacedRole: unplacedRole,
		};
	// Typically the event's entry ids did not resolve: nothing can be compared
	// with the boundary, so the cut would silently remove nothing.
	if (contentMessages > 0 && eventPositions.size === 0)
		return {
			placed: false,
			reason: "none of them has a branch position",
			firstUnplacedRole: unplacedRole,
		};
	let cutoffIndex = -1;
	let previous = -1;
	for (const [index, position] of eventPositions) {
		// Pi builds the context in branch order. An event that is not cannot be
		// cut by branch position without removing messages after the boundary.
		if (position <= previous)
			return {
				placed: false,
				reason: "the context messages are not in branch order",
				firstUnplacedRole: unplacedRole,
			};
		previous = position;
		if (position <= boundaryPosition) cutoffIndex = index;
	}
	return {
		placed: true,
		cutoffIndex,
		// A prompt with no branch position is judged by the event alone, as the
		// id lookup judges every prompt.
		promptReachesBoundary: (eventIndex) => {
			const promptPosition = eventPositions.get(eventIndex);
			if (promptPosition === undefined) return true;
			for (let p = promptPosition + 1; p <= boundaryPosition; p++) {
				const message = branch[p];
				if (
					message?.role === "user" &&
					!message.id.startsWith(SYNTH_USER_ID_PREFIX)
				)
					return false;
			}
			return true;
		},
	};
}

/**
 * The boundary each message array was last cut at by id. The early trim to the
 * cached boundary removes the boundary message from the pass's array, so the
 * head's own trim to the same boundary cannot find it by id and falls back to
 * branch positions; when those cannot place it either, the cut already happened
 * and there is nothing to report.
 */
const idCutBoundaryByMessages = new WeakMap<object, string>();

/**
 * Sessions whose unplaceable cut was already logged in the current pass. One
 * pass can try the same cut several times (the early trim to the cached
 * boundary, the head's own trim, an outgoing-fit rerun); the context handler
 * clears the session's entry when a pass starts.
 */
const unplacedCutLoggedSessions = new Set<string>();

/**
 * Let the next unplaceable cut for this session log again. The context handler
 * calls it when a pass starts and when it forgets a session.
 */
export function resetPiUnplacedCutLog(sessionId: string): void {
	unplacedCutLoggedSessions.delete(sessionId);
}

// Without the warning written here, a cut that silently fails looks like a
// session whose summaries cover nothing: the request keeps every message.
function logUnplacedCut(
	sessionId: string,
	boundaryMessageId: string,
	eventLength: number,
	reason: string,
	firstUnplacedRole: string,
): void {
	if (unplacedCutLoggedSessions.has(sessionId)) return;
	unplacedCutLoggedSessions.add(sessionId);
	logSession(
		sessionId,
		`pi history cut not placed: boundary ${boundaryMessageId} is not among the ${eventLength} context messages and ${reason}; first message without a branch position: ${firstUnplacedRole}; nothing was cut at this boundary`,
	);
}
export const __test = {
	trimPiMessagesToBoundary,
	renderFreshM0PiNonPersisted,
	clearPiMuralProcessCache,
	hasMuralProcessCache: (sessionId: string) =>
		cachedMuralBySession.has(sessionId),
	setProjectDocsReadObserverForTests(
		observer: (() => void) | undefined,
	): () => void {
		const previous = projectDocsReadObserverForTests;
		projectDocsReadObserverForTests = observer;
		return () => {
			projectDocsReadObserverForTests = previous;
		};
	},
};

const PI_M1_PLACEHOLDER =
	"<session-history-since>(no new content since last materialization)</session-history-since>";
const MAX_FORCED_MEMORIES_PER_DELTA = 10;
// Pi prefixes its dynamic legacy/ready marker with this stable renderer identity.
// readCurrentMarkers adds the compartment-derived suffix so a session upgrade
// invalidates m[0] exactly once.
const PI_M0_UPGRADE_STATE = "pi-m0m1-v2";
const EMPTY_MAX_COMPARTMENT_SEQ = -1;

export type PiCompartment = ReturnType<typeof getCompartments>[number];

type PiProjectDocsRender = ReturnType<typeof readProjectDocsCanonical>;

interface FrozenM0Inputs {
	docs: PiProjectDocsRender;
	markers: PiM0SnapshotMarkers;
	compartments: PiCompartment[];
	memories: Memory[];
	userProfile: UserMemory[];
	workspace: WorkspaceRenderContext;
	/**
	 * The mural's rows and cues, read in the same snapshot as the m[0] memories,
	 * so text and image describe one memory state. Undefined when no mural renders.
	 */
	muralPool?: MuralPool;
}

/**
 * Real-tokenizer size of ONLY the <session-history> slice of a rendered m[0]
 * (parity with OpenCode's historySliceTokens). The over-budget tightening loop
 * must measure the history block against the history budget, not the whole m[0]
 * — m[0] also carries <project-docs>/<user-profile>/<project-memory>, each with
 * its own budget. Charging those against the history budget over-tightens decay
 * and starves session-history. Returns 0 when there's no history slice.
 */
function historySliceTokensPi(m0Text: string): number {
	const slice = extractM0Block(m0Text, "session-history");
	return slice ? estimateTokens(slice) : 0;
}

/**
 * Fail-open wrapper around getActiveUserMemories (parity with OpenCode's
 * safeGetActiveUserMemories). On a DB that predates the user_memories table
 * (unmigrated / partially-initialized), the raw call throws "no such table:
 * user_memories"; OpenCode degrades to an empty profile, so Pi must too —
 * otherwise m[0] materialization crashes the whole transform on such DBs.
 */
function safeGetActiveUserMemoriesPi(db: ContextDatabase): UserMemory[] {
	try {
		return getActiveUserMemories(db);
	} catch (error) {
		if (String(error).includes("no such table: user_memories")) return [];
		throw error;
	}
}

export interface PiM0M1State {
	/** A wrapup can update recent summaries without replacing the cached baseline, even when the delta grows large. */
	skipPressureRefold?: boolean;
	/** Test hook before writer admission, before any m[1] render reads. */
	beforeCacheCommitForTest?: () => void;
	/** Runs after a HARD fold reads its m[0] inputs and before its mural resolves. */
	afterM0InputsReadForTest?: () => void;
	/**
	 * Lets the caller save state that must commit or roll back with a fold.
	 * Called once per fold attempt before the writer is taken, so it may read
	 * outside the lock. The callback it returns runs inside the fold's
	 * transaction just before COMMIT, with the head the fold will serve; a throw
	 * from it rolls the fold back. It must not await.
	 */
	onFoldPrepare?: () =>
		| ((db: ContextDatabase, head: PiFoldHead) => void)
		| undefined;
	/** These delivery fields are scoped to one context pass, never persisted. */
	freezePrefixForPass?: boolean;
	allowFreshContentionFallback?: boolean;
	preparedPrefix?: {
		result: PiM0M1InjectionResult;
		messages: PiAgentMessage[];
		trimBoundaryId: string | null;
		trimBoundaryPartial: boolean;
	};
	sessionId: string;
	projectIdentity: string;
	projectDirectory: string;
	/** When false, every memory-derived surface is omitted from m[0]/m[1]
	 *  (config `memory.enabled=false`): project memory, user profile, deltas, and
	 *  the memory mural. Docs are controlled independently by injectDocs.
	 *  Unset/true keeps memory on. */
	memoryEnabled?: boolean;
	/** Defaults true. When false, m[0] omits the <project-docs> block and docs hash. */
	injectDocs?: boolean;
	/** Memory-block trim budget (~4K). Bounds the <project-memory> block. */
	injectionBudgetTokens?: number;
	/** v2 decay-render history budget (~60K). Drives compartment tier demotion.
	 *  Distinct from injectionBudgetTokens — using the memory budget here would
	 *  over-demote every compartment. */
	historyBudgetTokens?: number;
	historyBudgetPolicyIdentity?: string;
	/** User-profile block budget (~4K). The m[1] new-user-profile delta is
	 *  trimmed to 25% of this (matches OpenCode renderM1). Defaults when unset. */
	userProfileBudgetTokens?: number;
	/** Provider-side cache-eviction signals for HARD-bust detection. */
	hardSignals?: PiM0HardSignals;
	/** Mural feature switch (`mural.enabled`). When
	 *  true and the fold's model accepts images, HARD materialization resolves
	 *  + renders the deterministic mural on demand and folds its image into the
	 *  cached baseline. Defer passes replay the baked-in bytes without re-render. */
	muralEnabled?: boolean;
	/** Explicit mural wire options for tests. When set, skips on-demand resolve
	 * during HARD materialization (mirrors OpenCode `M0M1RenderOptions.mural`). */
	mural?: MuralWireOptions;
	/** Keeps memory/docs injection while suppressing compartment history rendering and trimming. */
	compactionOff?: boolean;
}

/** The head a committed fold serves, as `injectM0M1Pi` puts it on the wire. */
export interface PiFoldHead {
	/** m[0]'s text; its mural block is left out when the fold resolved no mural. */
	m0Text: string;
	m1Text: string;
	/** The mural image sent after m[0]'s text, as a data URL, or null for none. */
	muralDataUrl: string | null;
}

const EMPTY_PI_PROJECT_DOCS: PiProjectDocsRender = {
	renderedBlock: "",
	canonicalHash: "",
};

function getRenderableCompartmentsPi(
	db: ContextDatabase,
	state: PiM0M1State,
): PiCompartment[] {
	return state.compactionOff ? [] : getCompartments(db, state.sessionId);
}

let projectDocsReadObserverForTests: (() => void) | undefined;

function readProjectDocsFromDirectory(
	projectDirectory: string,
): PiProjectDocsRender {
	projectDocsReadObserverForTests?.();
	return readProjectDocsCanonical(projectDirectory);
}

function readProjectDocsForPiM0(state: PiM0M1State): PiProjectDocsRender {
	return state.injectDocs !== false
		? readProjectDocsFromDirectory(state.projectDirectory)
		: EMPTY_PI_PROJECT_DOCS;
}

/**
 * The project path used for MEMORY reads only. Returns undefined when
 * `memory.enabled=false`, so every memory read short-circuits to its empty
 * value (mirrors OpenCode passing `projectPath: undefined`). Project docs use
 * the independent injectDocs flag.
 */
function memoryProjectPath(state: PiM0M1State): string | undefined {
	return state.memoryEnabled === false ? undefined : state.projectIdentity;
}

function resolveWorkspaceRenderContextPi(
	state: PiM0M1State,
	db: ContextDatabase,
): WorkspaceRenderContext {
	const memPath = memoryProjectPath(state);
	if (!memPath) {
		return {
			identities: [],
			expandedIdentities: [],
			ownIdentities: [],
			shareCategories: null,
			namesByIdentity: new Map(),
			canonicalIdentityByStoredPath: new Map(),
			isWorkspaced: false,
		};
	}
	const identitySet = resolveWorkspaceIdentitySet(db, memPath);
	const isWorkspaced = identitySet.identities.length > 1;
	const expanded = expandWorkspaceIdentitySetWithAliases(
		db,
		identitySet.identities,
	);
	const expandedIdentities = isWorkspaced
		? expanded.expandedIdentities
		: identitySet.identities;
	const canonicalIdentityByStoredPath = isWorkspaced
		? expanded.canonicalIdentityByStoredPath
		: new Map(identitySet.identities.map((identity) => [identity, identity]));
	let ownIdentities = expandedIdentities.filter(
		(identity) => canonicalIdentityByStoredPath.get(identity) === memPath,
	);
	if (ownIdentities.length === 0 && expandedIdentities.includes(memPath)) {
		ownIdentities = [memPath];
	}
	return {
		identities: identitySet.identities,
		expandedIdentities,
		ownIdentities,
		shareCategories: isWorkspaced
			? resolveWorkspaceShareCategories(db, memPath)
			: null,
		namesByIdentity: identitySet.namesByIdentity,
		canonicalIdentityByStoredPath,
		isWorkspaced,
	};
}

function sourceNamesForPiMemories(args: {
	memories: readonly Memory[];
	projectPath?: string;
	workspace: WorkspaceRenderContext;
}): Map<number, string> | undefined {
	if (!args.projectPath || !args.workspace.isWorkspaced) return undefined;
	const names = new Map<number, string>();
	for (const memory of args.memories) {
		const source = sourceNameForMemory(
			memory.projectPath,
			args.projectPath,
			args.workspace.identities,
			args.workspace.namesByIdentity,
			args.workspace.canonicalIdentityByStoredPath,
		);
		if (source) names.set(memory.id, source);
	}
	return names.size > 0 ? names : undefined;
}

export interface PiM0SnapshotMarkers {
	/**
	 * Highest staged `/ctx-rescore` selection rendered into these bytes. Selections
	 * staged later wait for the next natural rebuild of this head; a difference here
	 * never triggers one on its own.
	 */
	scoreSelectionWatermark?: number;
	maxCompartmentSeq: number;
	maxMemoryId: number;
	maxMutationId: number;
	maxMemoryMutationId: number;
	projectMemoryEpoch: number;
	workspaceFingerprint: string | null;
	projectUserProfileVersion: number;
	projectDocsHash: string;
	sessionFactsVersion: number;
	materializedAt: number;
	upgradeState: string;
	compartmentRenderEpoch: string | null;
	/** Records the renderer used by cached bytes; written on a natural HARD but never triggers one. */
	memoryRenderEpoch: string | null;
	lastBaselineEndMessageId: string | null;
	lastBaselineEndPartial: boolean;
	// HARD-bust markers (parity with OpenCode M0SnapshotMarkers) are captured
	// from PiM0HardSignals. Pi has no tool-set hash because it has no equivalent
	// tool-definition hook.
	systemHash: string;
	modelKey: string;
	// Pi sessions can switch projects in-process (`/cd`). NULL on legacy cached
	// rows means unknown and must not force a HARD fold by itself.
	projectIdentity: string | null;
	muralEnabled: boolean;
	renderBudgetIdentity: string;
	/** Numeric allowances used by the cached render; absent on older baselines. */
	renderedBudgets?: string | null;
}

/**
 * Runtime cache-eviction signals threaded into Pi's materialization decision
 * (parity with OpenCode M0HardSignals). systemHash + cacheExpired derive from
 * session_meta; modelKey comes from the volatile liveModelBySession map in
 * context-handler. toolSetHash is always "" on Pi (no tool.definition hook).
 * cacheExpired is recorded for logs only and never triggers a fold: resending
 * the same bytes after an idle expiry keeps signed thinking valid.
 */
export interface PiM0HardSignals {
	systemHash: string;
	modelKey: string;
	cacheExpired: boolean;
	lastResponseTime: number;
}

const EMPTY_PI_HARD_SIGNALS: PiM0HardSignals = {
	systemHash: "",
	modelKey: "",
	cacheExpired: false,
	lastResponseTime: 0,
};

function renderBudgetIdentityPi(state: PiM0M1State): string {
	return `m${state.injectionBudgetTokens ?? DEFAULT_MEMORY_BUDGET_TOKENS}-h${state.historyBudgetPolicyIdentity ?? state.historyBudgetTokens ?? DEFAULT_HISTORY_BUDGET_TOKENS}`;
}

export interface PiMaterializeMismatch {
	signal: string;
	cached: string | number | boolean | null;
	current: string | number | boolean | null;
}

export interface PiMaterializeDecision {
	value: boolean;
	reason: string | null;
	/** The exact compared values for the signal that fired. */
	mismatch?: PiMaterializeMismatch;
}

function piMaterializeMismatch(
	reason: string,
	signal: string,
	cached: PiMaterializeMismatch["cached"],
	current: PiMaterializeMismatch["current"],
): PiMaterializeDecision {
	return { value: true, reason, mismatch: { signal, cached, current } };
}

interface PiInjectionTokenCountCache {
	m0: string;
	m0Tokens: number;
	m1: string;
	m1Tokens: number;
}

const injectionTokenCountsBySession = new Map<
	string,
	PiInjectionTokenCountCache
>();

/** Process-local mirror of the mural payload persisted with the cached m0 row. */
interface CachedPiMural {
	dataUrl: string | null;
	contentHash: string | null;
}

const cachedMuralBySession = new Map<string, CachedPiMural>();

export function clearPiMuralProcessCache(sessionId?: string): void {
	if (sessionId) cachedMuralBySession.delete(sessionId);
	else cachedMuralBySession.clear();
}

function rememberPiMuralPayload(
	sessionId: string,
	dataUrl: string | null | undefined,
	contentHash: string | null | undefined,
): void {
	cachedMuralBySession.set(sessionId, {
		dataUrl: dataUrl ?? null,
		contentHash: contentHash ?? null,
	});
}

function rememberPiMural(
	sessionId: string,
	mural: MuralWireOptions | undefined,
): void {
	rememberPiMuralPayload(
		sessionId,
		mural?.enabled && mural.supportsVision ? mural.dataUrl : null,
		mural?.enabled && mural.supportsVision ? mural.contentHash : null,
	);
}

function muralForWire(sessionId: string): MuralWireOptions | undefined {
	const cached = cachedMuralBySession.get(sessionId);
	if (!cached?.dataUrl) return undefined;
	return {
		enabled: true,
		supportsVision: true,
		dataUrl: cached.dataUrl,
		contentHash: cached.contentHash ?? undefined,
	};
}

/** Convert a PNG data URL into Pi's native image content block (raw base64). */
function piImageFromDataUrl(dataUrl: string): PiImageContent | null {
	const match = /^data:(image\/[a-zA-Z0-9.+-]+);base64,(.+)$/s.exec(dataUrl);
	if (!match) return null;
	return { type: "image", mimeType: match[1], data: match[2] };
}

/** Whether {@link piImageFromDataUrl} accepts a URL, without copying its payload. */
const PI_IMAGE_DATA_URL_PREFIX = /^data:image\/[a-zA-Z0-9.+-]+;base64,[\s\S]/;

/**
 * Resolve mural wire options for a HARD fold. Explicit test `state.mural` wins;
 * otherwise gate on `muralEnabled` + vision capability via resolveMuralWire.
 * Returns undefined when the feature is off so renderM0Pi skips the block.
 */
function resolveMuralForM0Pi(
	state: PiM0M1State,
	db: ContextDatabase,
	modelKey: string,
	budgetTokens: number,
	mode: "persist" | "read-only" = "persist",
	capturedPool?: MuralPool,
): MuralWireOptions | undefined {
	if (state.memoryEnabled === false) return undefined;
	if (state.mural) return state.mural;
	if (!state.muralEnabled) return undefined;
	return resolveMuralWire(
		db,
		memoryProjectPath(state),
		modelKey,
		true,
		budgetTokens,
		mode,
		capturedPool,
	);
}

function cachedInjectionTokenCounts(
	sessionId: string,
	m0: string,
	m1: string,
): { m0Tokens: number; m1Tokens: number } {
	const cached = injectionTokenCountsBySession.get(sessionId);
	if (cached?.m0 === m0 && cached.m1 === m1) return cached;
	const counts = {
		m0,
		m0Tokens: estimateTokens(m0),
		m1,
		m1Tokens: m1 === PI_M1_PLACEHOLDER ? 0 : estimateTokens(m1),
	};
	injectionTokenCountsBySession.set(sessionId, counts);
	return counts;
}

export function clearPiInjectionTokenCountCache(sessionId: string): void {
	injectionTokenCountsBySession.delete(sessionId);
}

export interface PiRenderedCompartmentBoundary {
	endMessageId: string | null;
	ordinal: number | null;
}

export interface PiM0M1InjectionResult extends PiInjectionResult {
	m0Materialized: boolean;
	m0Reason: string | null;
	m0Bytes: number;
	m1Bytes: number;
	/**
	 * True when this pass lost the materialization retry race and used temporary
	 * fallback content instead of a freshly persisted session-history cache. Keep
	 * deferred marker signals armed in that case because the rendered boundary may
	 * not match the latest saved compartment snapshot.
	 */
	contentionExhausted: boolean;
	/** The replayed history markers did not confirm that the cached pair includes the newest summary. */
	wrapupPublicationUnconfirmed?: boolean;
	/** The compartment boundary actually represented by the m[0]/m[1] pair sent. */
	renderedBoundary: PiRenderedCompartmentBoundary;
	/**
	 * Watermark of the compartment coverage rendered into the m[1] delta THIS
	 * pass (max end ordinal / end message id of the compartments included in
	 * the m[1] render), derived from the SAME compartment snapshot the render
	 * used. NULL unless m[1] was freshly recomputed this pass without a
	 * contention fallback: the soft-refresh sibling-fallback serves a sibling's
	 * stale cached m[1] (recomputed=false while contentionExhausted stays
	 * false) and the pure-replay branch serves bytes rendered by an earlier
	 * pass — neither may certify coverage for compartments those bytes never
	 * contained, so the deferred-marker drain keeps its signal armed and
	 * retries on the next fresh render. Per-pass in-memory ONLY (never
	 * persisted): the drain reads it solely on busting passes that freshly
	 * recomputed m[1]; replay passes never evaluate the m[1] coverage arm.
	 */
	m1RenderedCoverage: PiRenderedCompartmentBoundary | null;
	/**
	 * Length of the non-reclaimable leading span: native system entries followed
	 * by the injected m[0] + m[1] pair. Anchor-GC skips this span because the
	 * injected users and native compaction snapshot have no message-entry id.
	 * LKG ownership still retains real ids for native system entries.
	 */
	syntheticLeadingCount: number;
}

function decodeCachedM0(value: Buffer | Uint8Array | null): string | null {
	if (!value) return null;
	return Buffer.from(value.buffer, value.byteOffset, value.byteLength).toString(
		"utf8",
	);
}

// v2: session_facts is retired as a render source (facts = promoted memories).
// The m[0] snapshot still carries a sessionFactsVersion field for shape
// stability, but it is pinned to 0 so it never drives re-materialization —
// fact changes no longer affect rendered bytes.
function getSessionFactsVersion(
	_db: ContextDatabase,
	_sessionId: string,
): number {
	return 0;
}

function normalizeCachedMaxCompartmentSeq(
	stored: number,
	compartments: readonly PiCompartment[],
): number {
	// Backward compatibility for legacy empty snapshots persisted with 0: only
	// reinterpret 0 as empty against the exact compartment snapshot used for the
	// cache-validity decision. If a seq-0 compartment exists, 0 is a real
	// watermark and must remain publishable; only a truly empty session upgrades
	// the legacy sentinel to EMPTY_MAX_COMPARTMENT_SEQ.
	if (stored === 0 && compartments.length === 0) {
		return EMPTY_MAX_COMPARTMENT_SEQ;
	}
	return stored;
}

function getCachedBoundary(
	db: ContextDatabase,
	sessionId: string,
): string | null {
	const row = db
		.prepare(
			"SELECT cached_m0_last_baseline_end_message_id AS boundary FROM session_meta WHERE session_id = ?",
		)
		.get(sessionId) as { boundary?: unknown } | undefined;
	return typeof row?.boundary === "string" && row.boundary.length > 0
		? row.boundary
		: null;
}

export function trimPiMessagesToCachedBoundary(
	db: ContextDatabase,
	sessionId: string,
	piMessages: PiAgentMessage[],
	entryIds: (string | undefined)[] | undefined,
	passSnapshot?: PiM0M1PassSnapshot,
): number {
	const row = passSnapshot?.cachedRow;
	const m0 = passSnapshot ? passSnapshot.sessionMeta.cachedM0Bytes : undefined;
	const m1 = passSnapshot ? passSnapshot.sessionMeta.cachedM1Bytes : undefined;
	const stored = passSnapshot
		? {
				m0,
				m1,
				boundary: row?.cached_m0_last_baseline_end_message_id,
			}
		: (db
				.prepare(
					`SELECT ${sessionRenderCacheSelect("cached_m0_bytes", "m0")},
					    ${sessionRenderCacheSelect("cached_m1_bytes", "m1")},
					    cached_m0_last_baseline_end_message_id AS boundary
					FROM session_meta WHERE session_id = ?`,
				)
				.get(sessionId) as
				| { m0?: unknown; m1?: unknown; boundary?: unknown }
				| undefined);
	if (!stored?.m0 || !stored.m1 || typeof stored.boundary !== "string")
		return 0;
	const boundary = stored.boundary;
	if (boundary.length === 0) return 0;
	const compartments =
		passSnapshot?.compartments ?? getCompartments(db, sessionId);
	const boundaryIsLive = compartments.some(
		(compartment) => compartment.endMessageId === boundary,
	);
	if (!boundaryIsLive) return 0;
	return trimPiMessagesToBoundary(
		piMessages,
		entryIds,
		boundary,
		true,
		sessionId,
		compartments.some(
			(c) => c.endMessageId === boundary && c.endBlockIndex != null,
		),
		(ids) => queueAutoSearchHintDecisionRetirement(db, sessionId, ids),
	);
}

/** Whether a cached or newly rendered history cut can hide a companion entry. */
export function piTrimMayRemoveEntries(args: {
	sessionId: string;
	messages: PiAgentMessage[];
	entryIds: (string | undefined)[];
	snapshot: PiM0M1PassSnapshot;
	isCandidate: (message: PiAgentMessage, index: number) => boolean;
}): boolean {
	const boundaries = new Set([
		args.snapshot.cachedRow?.cached_m0_last_baseline_end_message_id,
		lastBaselineEndMessageId(args.snapshot.compartments),
	]);
	for (const boundary of boundaries) {
		if (!boundary) continue;
		const projected = [...args.messages];
		// Projection must not retire durable decisions or splice the caller's IDs.
		trimPiMessagesToBoundary(
			projected,
			[...args.entryIds],
			boundary,
			false,
			args.sessionId,
			args.snapshot.compartments.some(
				(compartment) =>
					compartment.endMessageId === boundary &&
					compartment.endBlockIndex != null,
			),
		);
		const kept = new Set(projected);
		if (
			args.messages.some(
				(message, index) =>
					!kept.has(message) && args.isCandidate(message, index),
			)
		)
			return true;
	}
	return false;
}

function setCachedBoundary(
	db: ContextDatabase,
	sessionId: string,
	boundary: string | null,
): void {
	// The cut is part of the served head: moving it raises the saved-change
	// counter in the same transaction (raiseForHeadWrite).
	db.transaction(() => {
		const before = readStoredHead(db, sessionId);
		db.prepare(
			"UPDATE session_meta SET cached_m0_last_baseline_end_message_id = ? WHERE session_id = ?",
		).run(boundary, sessionId);
		raiseForHeadWrite(db, sessionId, before);
	}).immediate();
}

function getCachedMarkers(
	db: ContextDatabase,
	state: PiM0M1State,
	compartmentsForNormalization?: readonly PiCompartment[],
	metaOverride?: ReturnType<typeof getOrCreateSessionMeta>,
	cachedRowOverride?: CachedPiM0M1Row | null,
): PiM0SnapshotMarkers | null {
	const meta = metaOverride ?? getOrCreateSessionMeta(db, state.sessionId);
	if (!meta.cachedM0Bytes) return null;
	if (
		meta.cachedM0MaxCompartmentSeq === null ||
		meta.cachedM0MaxMemoryId === null ||
		meta.cachedM0MaxMutationId === null ||
		meta.cachedM0MaxMemoryMutationId === null ||
		meta.cachedM0ProjectMemoryEpoch === null ||
		meta.cachedM0ProjectUserProfileVersion === null ||
		meta.cachedM0ProjectDocsHash === null ||
		meta.cachedM0SessionFactsVersion === null ||
		meta.cachedM0MaterializedAt === null ||
		meta.cachedM0UpgradeState === null
	) {
		return null;
	}
	const compartments =
		compartmentsForNormalization ?? getRenderableCompartmentsPi(db, state);
	const cachedUpgradeIdentity = decodeCachedM0UpgradeIdentity(
		meta.cachedM0UpgradeState,
	);
	const maxCompartmentSeq = normalizeCachedMaxCompartmentSeq(
		meta.cachedM0MaxCompartmentSeq,
		compartments,
	);
	const cachedBoundary =
		cachedRowOverride === undefined
			? getCachedBoundary(db, state.sessionId)
			: typeof cachedRowOverride?.cached_m0_last_baseline_end_message_id ===
						"string" &&
					cachedRowOverride.cached_m0_last_baseline_end_message_id.length > 0
				? cachedRowOverride.cached_m0_last_baseline_end_message_id
				: null;
	// Invalidate a null cached boundary ONLY when the live snapshot actually has
	// a usable boundary — i.e. the cache is genuinely stale (a boundary appeared
	// since it was written). An empty `end_message_id` on the latest compartment
	// is a LEGITIMATE state (schema default ''; OpenCode degrades to "inject
	// without visible-prefix trimming"), so a materialize can correctly persist a
	// null boundary. Rejecting that every pass caused a re-materialize loop for
	// legacy / partially-upgraded sessions. When the live snapshot also has no
	// usable boundary, reuse the cache and let findCompartmentBoundaryForSnapshot
	// degrade to no-trim.
	const liveBoundary = lastBaselineEndMessageId(compartments);
	if (
		maxCompartmentSeq >= 0 &&
		cachedBoundary === null &&
		liveBoundary !== null
	) {
		return null;
	}
	return {
		maxCompartmentSeq,
		maxMemoryId: meta.cachedM0MaxMemoryId,
		maxMutationId: meta.cachedM0MaxMutationId,
		maxMemoryMutationId: meta.cachedM0MaxMemoryMutationId,
		projectMemoryEpoch: meta.cachedM0ProjectMemoryEpoch,
		workspaceFingerprint: meta.cachedM0WorkspaceFingerprint,
		projectUserProfileVersion: meta.cachedM0ProjectUserProfileVersion,
		projectDocsHash: meta.cachedM0ProjectDocsHash,
		sessionFactsVersion: meta.cachedM0SessionFactsVersion,
		materializedAt: meta.cachedM0MaterializedAt,
		scoreSelectionWatermark:
			cachedRowOverride === undefined
				? readAppliedScoreWatermark(db, state.sessionId)
				: (cachedRowOverride?.cached_m0_score_selection_watermark ?? 0),
		upgradeState: cachedUpgradeIdentity.upgradeState ?? "",
		compartmentRenderEpoch: cachedUpgradeIdentity.compartmentRenderEpoch,
		memoryRenderEpoch: cachedUpgradeIdentity.memoryRenderEpoch,
		// The boundary that was persisted WITH these cached m[0] bytes (may be
		// null for a legitimately-boundaryless baseline — see the guard above).
		lastBaselineEndMessageId: cachedBoundary,
		lastBaselineEndPartial: cachedRowOverride?.cached_trim_partial === 1,
		systemHash: meta.cachedM0SystemHash ?? "",
		modelKey: meta.cachedM0ModelKey ?? "",
		projectIdentity: meta.cachedM0ProjectIdentity ?? null,
		muralEnabled: cachedUpgradeIdentity.muralEnabled ?? false,
		renderBudgetIdentity: cachedUpgradeIdentity.renderBudgetIdentity ?? "",
		renderedBudgets: cachedUpgradeIdentity.renderedBudgets,
	};
}

function lastBaselineEndMessageId(
	compartments: readonly PiCompartment[],
): string | null {
	const last = compartments.at(-1);
	return last?.endMessageId && last.endMessageId.length > 0
		? last.endMessageId
		: null;
}

function isPartialBoundary(
	compartments: readonly PiCompartment[],
	id: string | null,
): boolean {
	return (
		id !== null &&
		compartments.some(
			(row) => row.endMessageId === id && row.endBlockIndex != null,
		)
	);
}

function readCurrentMarkers(
	db: ContextDatabase,
	state: PiM0M1State,
	projectDocsHash?: string,
): PiM0SnapshotMarkers {
	return readCurrentMarkersFromCompartments(
		db,
		state,
		getRenderableCompartmentsPi(db, state),
		projectDocsHash,
	);
}

function readCurrentMarkersFromCompartments(
	db: ContextDatabase,
	state: PiM0M1State,
	compartments: readonly PiCompartment[],
	projectDocsHash?: string,
	/**
	 * False on a non-HARD decision: the memory-id and memory-mutation heads are not read
	 * and come back as 0. Only a HARD fold's markers carry them, as its watermarks.
	 */
	memoryWatermarks = true,
): PiM0SnapshotMarkers {
	const memPath = memoryProjectPath(state);
	const workspace = resolveWorkspaceRenderContextPi(state, db);
	const maxMemoryId = !memoryWatermarks
		? 0
		: memPath
			? workspace.isWorkspaced
				? getMaxMemoryIdForProjects(
						db,
						workspace.expandedIdentities,
						workspace.ownIdentities,
						workspace.shareCategories,
					)
				: getMaxMemoryIdForProjects(db, [memPath])
			: 0;
	const projectState = memPath ? getProjectState(db, memPath) : undefined;
	const globalState = getProjectState(db, GLOBAL_USER_PROFILE_PROJECT_PATH);
	return {
		// reduce, not Math.max(...spread): a project with very many
		// compartments/memories (100K+) blows the call-stack arg limit and
		// throws RangeError, breaking m[0]/m[1] rendering for that session.
		// OpenCode uses SQL COALESCE(MAX(id),0) with no such limit.
		maxCompartmentSeq:
			compartments.length > 0
				? compartments.reduce(
						(max, compartment) =>
							compartment.sequence > max ? compartment.sequence : max,
						EMPTY_MAX_COMPARTMENT_SEQ,
					)
				: EMPTY_MAX_COMPARTMENT_SEQ,
		maxMemoryId,
		maxMutationId: getMaxM0MutationId(db, state.sessionId) ?? 0,
		maxMemoryMutationId: !memoryWatermarks
			? 0
			: memPath
				? workspace.isWorkspaced
					? (getMaxMemoryMutationIdForProjects(
							db,
							workspace.expandedIdentities,
						) ?? 0)
					: (getMaxMemoryMutationId(db, memPath) ?? 0)
				: 0,
		projectMemoryEpoch: projectState?.projectMemoryEpoch ?? 0,
		workspaceFingerprint: workspace.isWorkspaced
			? computeWorkspaceEpochFingerprint(db, workspace.identities)
			: null,
		projectUserProfileVersion: globalState?.projectUserProfileVersion ?? 0,
		projectDocsHash:
			projectDocsHash ?? readProjectDocsForPiM0(state).canonicalHash,
		sessionFactsVersion: getSessionFactsVersion(db, state.sessionId),
		materializedAt: Date.now(),
		// Dynamic upgrade state (parity with OpenCode getUpgradeState): suffix
		// "legacy" when any legacy=1 compartment remains, else "ready". A recomp
		// that rebuilds legacy rows into tiered ones flips the marker so m[0]
		// re-materializes with the rebuilt content. A static const would leave Pi
		// serving stale legacy-rendered m[0] after the rebuild.
		upgradeState: `${PI_M0_UPGRADE_STATE}:${
			compartments.some((c) => c.legacy === 1) ? "legacy" : "ready"
		}`,
		compartmentRenderEpoch: COMPARTMENT_RENDER_EPOCH,
		memoryRenderEpoch: MEMORY_RENDER_FORMAT_EPOCH,
		lastBaselineEndMessageId: lastBaselineEndMessageId(compartments),
		lastBaselineEndPartial: isPartialBoundary(
			compartments,
			lastBaselineEndMessageId(compartments),
		),
		systemHash: (state.hardSignals ?? EMPTY_PI_HARD_SIGNALS).systemHash,
		modelKey: piModelRefToCanonical(
			(state.hardSignals ?? EMPTY_PI_HARD_SIGNALS).modelKey,
		),
		projectIdentity: state.projectIdentity,
		muralEnabled: state.muralEnabled === true,
		renderBudgetIdentity: renderBudgetIdentityPi(state),
		renderedBudgets: renderedBudgetSnapshot(
			state.injectionBudgetTokens ?? DEFAULT_MEMORY_BUDGET_TOKENS,
			state.historyBudgetTokens ?? DEFAULT_HISTORY_BUDGET_TOKENS,
		),
	};
}

export function mustMaterializePi(
	state: PiM0M1State,
	db: ContextDatabase,
	currentCompartmentsOverride?: readonly PiCompartment[],
	passSnapshot?: PiM0M1PassSnapshot,
): PiMaterializeDecision {
	const meta =
		passSnapshot?.sessionMeta ?? getOrCreateSessionMeta(db, state.sessionId);
	if (!meta.cachedM0Bytes) return { value: true, reason: "first_render" };
	if (!meta.cachedM1Bytes) return { value: true, reason: "cached_m1_missing" };
	// Keep invalid cached baselines on the guarded materialize path. The
	// cache_invalid branch below does not have its own contention fallback, so
	// detecting empty decoded bytes here prevents a lease-contention false
	// negative from dropping m[0]/m[1] entirely.
	if (!decodeCachedM0(meta.cachedM0Bytes)) {
		return { value: true, reason: "cache_invalid" };
	}
	// Accept a caller-provided snapshot so the materialize decision and the
	// subsequent cached-marker reload in injectM0M1Pi normalize against the SAME
	// compartment set. Re-reading here (when the caller already read) opened a
	// TOCTOU where a count change between the decision and the reload could flip
	// markers to null and escape to the unguarded re-materialize path.
	const currentCompartments =
		currentCompartmentsOverride ?? getRenderableCompartmentsPi(db, state);
	const current = readCurrentMarkersFromCompartments(
		db,
		state,
		currentCompartments,
		// Project-doc edits are deliberately soft: they ride the next natural HARD
		// fold. Reuse the persisted hash for the cache decision so defer passes do
		// not synchronously read and fingerprint docs they cannot materialize.
		meta.cachedM0ProjectDocsHash ?? undefined,
		// The materialization decision reads no memory or mutation-log head: none of its HARD triggers uses them.
		false,
	);
	const cached = getCachedMarkers(
		db,
		state,
		currentCompartments,
		meta,
		passSnapshot?.cachedRow,
	);
	if (cached === null) {
		return { value: true, reason: "cache_invalid" };
	}
	// Compartment byte-shape changes fold cached m[0] exactly once. Memory
	// selection epochs are ride-only: they persist on the next natural HARD so a
	// defer pass cannot change an existing session's frozen prefix.
	if (cached.compartmentRenderEpoch !== current.compartmentRenderEpoch) {
		return piMaterializeMismatch(
			"compartment_render_epoch",
			"compartmentRenderEpoch",
			cached.compartmentRenderEpoch,
			current.compartmentRenderEpoch,
		);
	}
	if (cached.muralEnabled !== current.muralEnabled) {
		return piMaterializeMismatch(
			`render_config:mural(${cached.muralEnabled}→${current.muralEnabled})`,
			"muralEnabled",
			cached.muralEnabled,
			current.muralEnabled,
		);
	}
	if (
		renderBudgetIdentityChanged(
			cached.renderBudgetIdentity,
			current.renderBudgetIdentity,
		)
	) {
		return piMaterializeMismatch(
			`render_config:budget(${cached.renderBudgetIdentity}→${current.renderBudgetIdentity})`,
			"renderBudgetIdentity",
			cached.renderBudgetIdentity,
			current.renderBudgetIdentity,
		);
	}
	const budgetShrinkReason = renderedBudgetShrinkReason(
		cached.renderedBudgets,
		current.renderedBudgets,
	);
	if (budgetShrinkReason) {
		return piMaterializeMismatch(
			budgetShrinkReason,
			"renderedBudgets",
			cached.renderedBudgets ?? null,
			current.renderedBudgets ?? null,
		);
	}
	// ── HARD: provider-side cache eviction (the cache was already dead) ──
	// Parity with OpenCode mustMaterialize. An empty current signal means
	// "unknown this pass" and is never treated as a change. Pi never produces a
	// toolSetHash (no tool.definition hook), so that branch is effectively inert
	// on Pi — kept for structural parity. See PARITY.md.
	const hard = state.hardSignals ?? EMPTY_PI_HARD_SIGNALS;
	const canonicalHardModelKey = piModelRefToCanonical(hard.modelKey);
	const canonicalCachedModelKey = piModelRefToCanonical(
		meta.cachedM0ModelKey ?? "",
	);
	if (
		canonicalHardModelKey !== "" &&
		canonicalHardModelKey !== canonicalCachedModelKey
	) {
		return piMaterializeMismatch(
			"model_change",
			"modelKey",
			canonicalCachedModelKey,
			canonicalHardModelKey,
		);
	}
	if (
		hard.systemHash !== "" &&
		hard.systemHash !== (meta.cachedM0SystemHash ?? "")
	) {
		return piMaterializeMismatch(
			"system_hash",
			"systemHash",
			meta.cachedM0SystemHash ?? "",
			hard.systemHash,
		);
	}
	// Pi can switch projects within the same session (`/cd`). Legacy cached rows
	// have a NULL marker: treat that as unknown/MATCH so the
	// first post-upgrade no-switch pass does not HARD-fold existing sessions.
	if (
		meta.cachedM0ProjectIdentity !== null &&
		meta.cachedM0ProjectIdentity !== state.projectIdentity
	) {
		return piMaterializeMismatch(
			"project_change",
			"projectIdentity",
			meta.cachedM0ProjectIdentity,
			state.projectIdentity,
		);
	}
	// An idle expiry (cacheExpired) is deliberately not a trigger (parity with
	// OpenCode): when only the provider forgot the cache, resending the same
	// bytes keeps every signed thinking block valid and costs the same re-read.

	// ── HARD: genuine m[0] CONTENT change ──
	if (cached.upgradeState !== current.upgradeState) {
		return piMaterializeMismatch(
			"renderer_upgrade",
			"upgradeState",
			cached.upgradeState,
			current.upgradeState,
		);
	}
	// External memory and workspace changes do not request a baseline rebuild.
	// Use !== (not >), matching OpenCode mustMaterialize: a max-id that DECREASES
	// (revert / message.removed shrinking the compartment or mutation set) must
	// still invalidate m[0]. A '>' comparison would miss a decrease and serve a
	// stale cached baseline.
	if (current.maxMutationId !== (meta.cachedM0MaxMutationId ?? 0)) {
		return piMaterializeMismatch(
			"pending_mutations",
			"maxMutationId",
			meta.cachedM0MaxMutationId ?? 0,
			current.maxMutationId,
		);
	}
	// new_compartment is NOT a trigger (parity with OpenCode — Bug 1 fix): new
	// compartments are an m[1] delta (renderM1Pi readNewCompartments WHERE
	// sequence > cachedM0Seq, normalized via normalizeCachedMaxCompartmentSeq in
	// the render path), folded into m[0] only on a HARD bust.
	// project_user_profile_version is also NOT a trigger: additive user-profile
	// rides the m[1] <new-user-profile> delta.
	// No memory row or mutation-log head is a materialization trigger (parity
	// with OpenCode), and the decision does not read them. A busting SOFT renders
	// no memory rows: other writers' inserts and edits reach the prompt at the next
	// HARD fold, and this session's own agent edits ride m[1] as fragments.
	// projectDocsHash is also NOT a trigger: docs-only edits ride along until a
	// natural HARD fold, which reads fresh docs and persists the hash matching the
	// bytes it rendered.
	// session_facts is retired as a render source (facts = promoted memories),
	// so its version is pinned to 0 and never triggers either.
	return { value: false, reason: null };
}

function renderUserProfileBlock(
	db: ContextDatabase,
	wrapper = "user-profile",
	memoriesOverride?: UserMemory[],
): string {
	const memories = memoriesOverride ?? safeGetActiveUserMemoriesPi(db);
	if (memories.length === 0) return "";
	return `<${wrapper}>\n${memories
		.map(
			(memory) =>
				`- ${escapeXmlContent(renderUserProfileContent(memory.content))}`,
		)
		.join("\n")}\n</${wrapper}>`;
}

export function renderM0Pi(
	state: PiM0M1State,
	db: ContextDatabase,
	projectDocs = readProjectDocsForPiM0(state).renderedBlock,
	decayPressureMultiplier = 1,
	// Atomic-snapshot override: when materializeM0Pi reads markers + memories in
	// one transaction, it passes the SAME memory set here so the rendered m[0]
	// can't include a memory whose id is above the persisted maxMemoryId watermark
	// (which would duplicate it across the m[0]/m[1] split). Mirrors OpenCode,
	// where renderM0 takes memories as a parameter rather than re-reading.
	memoriesOverride?: Memory[],
	compartmentsOverride?: PiCompartment[],
	userProfileOverride?: UserMemory[],
	workspaceOverride?: WorkspaceRenderContext,
	/** Optional mural wire options (HARD fold only). When vision-capable, emits
	 *  the `<memory-mural>` marker block; the PNG rides as a separate image part. */
	mural?: { enabled: boolean; supportsVision: boolean; dataUrl?: string },
): string {
	const memPath = memoryProjectPath(state);
	const workspace =
		workspaceOverride ?? resolveWorkspaceRenderContextPi(state, db);
	const allMemories =
		memoriesOverride ??
		(memPath
			? workspace.isWorkspaced
				? getMemoriesByProjects(
						db,
						workspace.expandedIdentities,
						["active", "permanent"],
						Date.now(),
						workspace.ownIdentities,
						workspace.shareCategories,
					)
				: getMemoriesByProject(db, memPath, ["active", "permanent"])
			: []);
	// Use the V2 trim + render helpers (shared with OpenCode) so both harnesses
	// emit the same category-grouped `#id: fact` bytes and use the same
	// permanent-first / importance-DESC selection. A divergent shape here would
	// put different bytes on the wire between OpenCode and Pi.
	// Always trim with the default memory-budget fallback (matching OpenCode),
	// not gated on a truthy injectionBudgetTokens — an unset budget must NOT mean
	// "render every memory untrimmed", which would grow m[0] without bound.
	const memoryRenderOptions: MemoryRenderOptions = {
		sourceNameByMemoryId: sourceNamesForPiMemories({
			memories: allMemories,
			projectPath: memPath,
			workspace,
		}),
	};
	const memories =
		allMemories.length > 0
			? workspace.isWorkspaced
				? trimWorkspaceMemoriesToBudgetV2(
						state.sessionId,
						allMemories,
						state.injectionBudgetTokens ?? DEFAULT_MEMORY_BUDGET_TOKENS,
						workspace,
						memoryRenderOptions,
					).renderOrder
				: trimMemoriesToBudgetV2(
						state.sessionId,
						allMemories,
						state.injectionBudgetTokens ?? DEFAULT_MEMORY_BUDGET_TOKENS,
					).renderOrder
			: allMemories;
	const memoryBlock =
		memories.length > 0
			? renderMemoryBlockV2(memories, "project-memory", memoryRenderOptions)
			: undefined;
	// v2: decay-render compartments via the shared module (same validated curve
	// as OpenCode). Facts are NOT rendered (v2 faithful: facts = promoted
	// memories, surfaced via memoryBlock / <project-memory>).
	// The decay-pressure multiplier maps to a proportionally tighter effective
	// budget (lower budget → higher curve pressure → more demotion), keeping the
	// shared decay-curve as the single source of pressure math — same approach as
	// OpenCode renderM0. The materialize loop escalates it when m[0] is over budget.
	const baseHistoryBudget = historyLocalBudget(
		state.historyBudgetTokens ?? DEFAULT_HISTORY_BUDGET_TOKENS,
		piModelRefToCanonical(state.hardSignals?.modelKey ?? ""),
	);
	const decayed = renderDecayedCompartments({
		compartments:
			compartmentsOverride ??
			db
				.transaction(
					() =>
						projectCompartmentScores(
							db,
							state.sessionId,
							getRenderableCompartmentsPi(db, state),
							readAppliedScoreWatermark(db, state.sessionId),
						).compartments,
				)
				.deferred(),
		// v2: use the HISTORY budget (~60K), not the memory injection budget (~4K).
		// Falling back to the memory budget would over-demote every compartment.
		historyBudgetTokens:
			baseHistoryBudget / Math.max(1, decayPressureMultiplier),
	});
	// Sibling-block layout MUST match OpenCode renderM0 exactly (otherwise the
	// two harnesses put different bytes on the wire for the same state):
	//   <project-docs>   — sibling
	//   <user-profile>   — sibling
	//   <session-history>…decayed COMPARTMENTS ONLY…</session-history>
	//   <project-memory> — sibling
	// The <session-history> wrapper contains ONLY the decayed compartments — it
	// does NOT envelope project-docs / user-profile / project-memory. Sections
	// joined by "\n\n".
	const sections: string[] = [];
	if (projectDocs.length > 0) sections.push(projectDocs);
	// Baseline user-profile MUST be trimmed to budget, matching OpenCode renderM0.
	// Rendering all active user memories untrimmed would put different (larger)
	// bytes on the wire than OpenCode for the same state, and let m[0] grow
	// without bound as the global user-profile accumulates.
	const trimmedProfile = trimUserMemoriesToBudget(
		state.memoryEnabled === false
			? []
			: (userProfileOverride ?? safeGetActiveUserMemoriesPi(db)),
		state.userProfileBudgetTokens ?? DEFAULT_USER_PROFILE_BUDGET_TOKENS,
	);
	const userProfile = renderUserProfileBlock(
		db,
		"user-profile",
		trimmedProfile,
	);
	if (userProfile.length > 0) sections.push(userProfile);
	if (!state.compactionOff) {
		sections.push(
			decayed.length > 0
				? `<session-history>\n${decayed}\n</session-history>`
				: "<session-history></session-history>",
		);
	}
	if (memoryBlock) sections.push(memoryBlock);
	// Sibling layout parity with OpenCode renderM0: mural marker after memories.
	if (mural?.enabled && mural.supportsVision && mural.dataUrl) {
		sections.push(MEMORY_MURAL_BLOCK);
	}
	return sections.join("\n\n").trim();
}

function renderedMemoryIdsForPi(
	state: PiM0M1State,
	memories: readonly Memory[],
	workspace?: WorkspaceRenderContext,
	db?: ContextDatabase,
): number[] {
	if (memories.length === 0) return [];
	const resolvedWorkspace =
		workspace ?? (db ? resolveWorkspaceRenderContextPi(state, db) : undefined);
	const renderOptions: MemoryRenderOptions = resolvedWorkspace
		? {
				sourceNameByMemoryId: sourceNamesForPiMemories({
					memories,
					projectPath: memoryProjectPath(state),
					workspace: resolvedWorkspace,
				}),
			}
		: {};
	const trimmed = resolvedWorkspace?.isWorkspaced
		? trimWorkspaceMemoriesToBudgetV2(
				state.sessionId,
				[...memories],
				state.injectionBudgetTokens ?? DEFAULT_MEMORY_BUDGET_TOKENS,
				resolvedWorkspace,
				renderOptions,
			)
		: trimMemoriesToBudgetV2(
				state.sessionId,
				[...memories],
				state.injectionBudgetTokens ?? DEFAULT_MEMORY_BUDGET_TOKENS,
			);
	return trimmed.renderOrder.map((memory) => memory.id);
}

/** Raised when the m[0] snapshot changed between the read-markers phase and the
 *  persist phase (a concurrent writer — sibling Pi/OpenCode process sharing the
 *  same SQLite DB, or the historian — mutated state mid-materialization). Caught
 *  by the retry wrapper so we never cache m[0] bytes that no longer match the
 *  markers they were rendered from. */
function isTransientSqliteLockError(error: unknown): boolean {
	if (!error || typeof error !== "object") return false;
	const { code, message } = error as { code?: unknown; message?: unknown };
	if (typeof code === "string") {
		if (code === "SQLITE_BUSY" || code === "SQLITE_LOCKED") return true;
	}
	if (typeof message === "string") {
		return (
			/database is locked/i.test(message) ||
			/sqlite_(busy|locked)/i.test(message)
		);
	}
	return false;
}

export class PiMaterializeContentionError extends Error {
	constructor(reason: string) {
		super(`pi m[0] materialization contention: ${reason}`);
		this.name = "PiMaterializeContentionError";
	}
}

function readFrozenM0InputsPi(
	state: PiM0M1State,
	db: ContextDatabase,
	docs = readProjectDocsForPiM0(state),
	memoryCutoff?: number,
	scoreSelector: "latest" | number = readAppliedScoreWatermark(
		db,
		state.sessionId,
	),
): FrozenM0Inputs {
	// Read every render source and its corresponding watermark as one short DB
	// transaction. Reload base compartments here rather than using the earlier
	// pass snapshot, so source identities and score selections belong to this read.
	// Rendering happens later, but m[0] bytes and m[1] watermarks now
	// share the same frozen compartments/memories/user-profile set; a concurrent
	// writer cannot make m[0] include rows that m[1] still considers "new".
	const memPath = memoryProjectPath(state);
	const read = db.transaction(() => {
		const workspace = resolveWorkspaceRenderContextPi(state, db);
		const projected = projectCompartmentScores(
			db,
			state.sessionId,
			getRenderableCompartmentsPi(db, state),
			scoreSelector,
		);
		const compartments = projected.compartments;
		const memories = memPath
			? workspace.isWorkspaced
				? getMemoriesByProjects(
						db,
						workspace.expandedIdentities,
						["active", "permanent"],
						memoryCutoff,
						workspace.ownIdentities,
						workspace.shareCategories,
					)
				: getMemoriesByProject(
						db,
						memPath,
						["active", "permanent"],
						memoryCutoff,
					)
			: [];
		const userProfile =
			state.memoryEnabled === false ? [] : safeGetActiveUserMemoriesPi(db);
		const muralPool =
			memPath &&
			state.memoryEnabled !== false &&
			state.muralEnabled === true &&
			!state.mural
				? readMuralPool(db, memPath)
				: undefined;
		const projectState = memPath ? getProjectState(db, memPath) : undefined;
		const globalState = getProjectState(db, GLOBAL_USER_PROFILE_PROJECT_PATH);
		const markers: PiM0SnapshotMarkers = {
			scoreSelectionWatermark: projected.watermark,
			maxCompartmentSeq: compartments.reduce(
				(max, compartment) =>
					compartment.sequence > max ? compartment.sequence : max,
				EMPTY_MAX_COMPARTMENT_SEQ,
			),
			maxMemoryId: memPath
				? workspace.isWorkspaced
					? getMaxMemoryIdForProjects(
							db,
							workspace.expandedIdentities,
							workspace.ownIdentities,
							workspace.shareCategories,
						)
					: getMaxMemoryIdForProjects(db, [memPath])
				: 0,
			maxMutationId: getMaxM0MutationId(db, state.sessionId) ?? 0,
			maxMemoryMutationId: memPath
				? workspace.isWorkspaced
					? (getMaxMemoryMutationIdForProjects(
							db,
							workspace.expandedIdentities,
						) ?? 0)
					: (getMaxMemoryMutationId(db, memPath) ?? 0)
				: 0,
			projectMemoryEpoch: projectState?.projectMemoryEpoch ?? 0,
			workspaceFingerprint: workspace.isWorkspaced
				? computeWorkspaceEpochFingerprint(db, workspace.identities)
				: null,
			projectUserProfileVersion: globalState?.projectUserProfileVersion ?? 0,
			projectDocsHash: docs.canonicalHash,
			sessionFactsVersion: getSessionFactsVersion(db, state.sessionId),
			materializedAt: memoryCutoff ?? Date.now(),
			upgradeState: `${PI_M0_UPGRADE_STATE}:${
				compartments.some((c) => c.legacy === 1) ? "legacy" : "ready"
			}`,
			compartmentRenderEpoch: COMPARTMENT_RENDER_EPOCH,
			memoryRenderEpoch: MEMORY_RENDER_FORMAT_EPOCH,
			lastBaselineEndMessageId: lastBaselineEndMessageId(compartments),
			lastBaselineEndPartial: isPartialBoundary(
				compartments,
				lastBaselineEndMessageId(compartments),
			),
			systemHash: (state.hardSignals ?? EMPTY_PI_HARD_SIGNALS).systemHash,
			modelKey: piModelRefToCanonical(
				(state.hardSignals ?? EMPTY_PI_HARD_SIGNALS).modelKey,
			),
			projectIdentity: state.projectIdentity,
			muralEnabled:
				state.memoryEnabled !== false && state.muralEnabled === true,
			renderBudgetIdentity: renderBudgetIdentityPi(state),
			renderedBudgets: renderedBudgetSnapshot(
				state.injectionBudgetTokens ?? DEFAULT_MEMORY_BUDGET_TOKENS,
				state.historyBudgetTokens ?? DEFAULT_HISTORY_BUDGET_TOKENS,
			),
		};
		return {
			docs,
			markers,
			compartments,
			memories,
			userProfile,
			workspace,
			muralPool,
		};
	});
	return read.deferred();
}

function renderFreshM0PiNonPersisted(
	state: PiM0M1State,
	db: ContextDatabase,
): {
	m0: string;
	snapshotMarkers: PiM0SnapshotMarkers;
	renderedMemoryIds: number[];
} {
	const docs = readProjectDocsForPiM0(state);
	const cachedMaterializedAt =
		readSessionMeta(db, state.sessionId).cachedM0MaterializedAt ?? 0;
	const frozen = readFrozenM0InputsPi(state, db, docs, cachedMaterializedAt);
	// CACHE STABILITY: materializedAt feeds the m[1] expiry cutoff. It must be
	// stable across consecutive fallback passes, so reuse the last persisted value
	// (or 0 when no cached baseline exists) rather than live Date.now().
	frozen.markers.materializedAt = cachedMaterializedAt;
	const historyBudget = historyLocalBudget(
		state.historyBudgetTokens ?? DEFAULT_HISTORY_BUDGET_TOKENS,
		piModelRefToCanonical(state.hardSignals?.modelKey ?? ""),
	);
	const memoryBudget =
		state.injectionBudgetTokens ?? DEFAULT_MEMORY_BUDGET_TOKENS;
	// Render the same mural image a full history rebuild would, so the bytes match
	// what the next saved rebuild serves, but without saving it: this fallback runs
	// only because another process holds the database write lock.
	const mural = resolveMuralForM0Pi(
		state,
		db,
		frozen.markers.modelKey,
		memoryBudget,
		"read-only",
		frozen.muralPool,
	);
	rememberPiMural(state.sessionId, mural);
	let dpm = 1;
	let m0 = renderM0Pi(
		state,
		db,
		docs.renderedBlock,
		dpm,
		frozen.memories,
		frozen.compartments,
		frozen.userProfile,
		frozen.workspace,
		mural,
	);
	let attempts = 0;
	while (
		historyBudget > 0 &&
		historySliceTokensPi(m0) > historyBudget * 1.05 &&
		attempts < 3
	) {
		dpm *= 1.15;
		m0 = renderM0Pi(
			state,
			db,
			docs.renderedBlock,
			dpm,
			frozen.memories,
			frozen.compartments,
			frozen.userProfile,
			frozen.workspace,
			mural,
		);
		attempts += 1;
	}
	return {
		m0,
		snapshotMarkers: frozen.markers,
		renderedMemoryIds: renderedMemoryIdsForPi(
			state,
			frozen.memories,
			frozen.workspace,
			db,
		),
	};
}

export function materializeM0Pi(
	state: PiM0M1State,
	db: ContextDatabase,
	passSnapshot?: PiM0M1PassSnapshot,
): {
	m0: string;
	m1: string;
	snapshotMarkers: PiM0SnapshotMarkers;
	renderedMemoryIds: number[];
} {
	// Phase 1 (no lock): freeze and render m[0]. The m[1] delta is read and
	// rendered under the writer so its selection and history match the commit.
	const docs = passSnapshot?.projectDocs ?? readProjectDocsForPiM0(state);
	if (passSnapshot && passSnapshot.projectDocs === undefined) {
		passSnapshot.projectDocs = docs;
	}
	const foldMaterializedAt = Date.now();
	const frozen = readFrozenM0InputsPi(
		state,
		db,
		docs,
		foldMaterializedAt,
		"latest",
	);
	const snapshotMarkers = frozen.markers;

	const snapshotMemories = frozen.memories;
	const snapshotCompartments = frozen.compartments;
	const snapshotUserProfile = frozen.userProfile;
	const renderedMemoryIds = renderedMemoryIdsForPi(
		state,
		snapshotMemories,
		frozen.workspace,
		db,
	);
	// On-demand mural: runs INSIDE the HARD fold only (not on defers). Explicit
	// test-supplied `state.mural` wins; otherwise resolve from muralEnabled +
	// this fold's model key. Baked-in cachedMuralBySession replays on defer.
	const memoryBudget =
		state.injectionBudgetTokens ?? DEFAULT_MEMORY_BUDGET_TOKENS;
	state.afterM0InputsReadForTest?.();
	// The mural draws from the pool read with the m[0] memories, never from live
	// rows, so a write after the frozen read cannot give text and image different
	// memory states.
	const mural = resolveMuralForM0Pi(
		state,
		db,
		snapshotMarkers.modelKey,
		memoryBudget,
		"persist",
		frozen.muralPool,
	);
	const frozenMuralDataUrl =
		mural?.enabled && mural.supportsVision ? (mural.dataUrl ?? null) : null;
	const frozenMuralHash =
		mural?.enabled && mural.supportsVision ? (mural.contentHash ?? null) : null;
	// Over-budget tightening loop (matches OpenCode materializeM0): if the
	// rendered m[0] exceeds the history budget, escalate the decay pressure and
	// re-render up to 3x so tight budgets demote more aggressively. Without this,
	// Pi would select different (looser) tiers than OpenCode under budget pressure.
	let decayPressureMultiplier = 1;
	let m0 = renderM0Pi(
		state,
		db,
		docs.renderedBlock,
		decayPressureMultiplier,
		snapshotMemories,
		snapshotCompartments,
		snapshotUserProfile,
		frozen.workspace,
		mural,
	);
	const historyBudget = historyLocalBudget(
		state.historyBudgetTokens ?? DEFAULT_HISTORY_BUDGET_TOKENS,
		piModelRefToCanonical(state.hardSignals?.modelKey ?? ""),
	);
	let attempts = 0;
	while (
		historyBudget > 0 &&
		historySliceTokensPi(m0) > historyBudget * 1.05 &&
		attempts < 3
	) {
		decayPressureMultiplier *= 1.15;
		m0 = renderM0Pi(
			state,
			db,
			docs.renderedBlock,
			decayPressureMultiplier,
			snapshotMemories,
			snapshotCompartments,
			snapshotUserProfile,
			frozen.workspace,
			mural,
		);
		attempts += 1;
	}
	const m0Bytes = Buffer.from(m0, "utf8");

	const steps = new WriteTransactionSteps();
	snapshotMarkers.materializedAt = foldMaterializedAt;
	const upgradeIdentity = withCachedM0MemoryIds(
		encodeCachedM0UpgradeIdentity(
			snapshotMarkers.upgradeState,
			snapshotMarkers.compartmentRenderEpoch,
			snapshotMarkers.muralEnabled,
			snapshotMarkers.renderBudgetIdentity,
			snapshotMarkers.memoryRenderEpoch,
			snapshotMarkers.renderedBudgets ?? null,
		),
		renderedMemoryIds,
	);
	steps.mark("pre_metadata");
	state.beforeCacheCommitForTest?.();
	const commitFold = state.onFoldPrepare?.();
	// Validate the m[0] snapshot, render m[1], and persist the pair atomically.
	let writer: ReturnType<typeof beginPrefixWrite>;
	// Node exposes isTransaction, not Bun's inTransaction. Keep the cached
	// prefix update in the open transaction so it commits or rolls back with
	// the persisted removal of thinking signed against the previous prefix.
	const nested = isSqliteTransactionOpen(db);
	try {
		if (!nested) db.exec("BEGIN IMMEDIATE");
		writer = beginPrefixWrite(db, nested);
	} catch (error) {
		if (isTransientSqliteLockError(error)) {
			throw new PiMaterializeContentionError("begin immediate locked");
		}
		throw error;
	}
	const transactionStartedAt = performance.now();
	steps.reset();
	try {
		// The head this write replaces: a changed head raises the saved-change
		// counter in this same transaction (raiseForHeadWrite).
		const headBefore = readStoredHead(db, state.sessionId);
		// The lock-time marker check must describe the bytes rendered above. Reusing
		// that HARD-fold document snapshot avoids a second stat/read pair and prevents
		// pairing the first render with a later on-disk hash.
		const current = readCurrentMarkers(db, state, docs.canonicalHash);
		// maxMemoryId deliberately EXCLUDED (parity with OpenCode materializeM0):
		// a memory inserted after this fold's read is not lost, because this fold's
		// own m[1], rendered under the writer below, admits rows above the fold's
		// maxMemoryId. The memory-mutation cursor IS included: a log row written
		// after the read would make this fold's m[0] stale, so the fold retries.
		const memoryEpochStale =
			current.workspaceFingerprint !== null ||
			snapshotMarkers.workspaceFingerprint !== null
				? current.workspaceFingerprint !== snapshotMarkers.workspaceFingerprint
				: current.projectMemoryEpoch !== snapshotMarkers.projectMemoryEpoch;
		const stale =
			memoryEpochStale ||
			current.projectUserProfileVersion !==
				snapshotMarkers.projectUserProfileVersion ||
			current.maxCompartmentSeq !== snapshotMarkers.maxCompartmentSeq ||
			current.maxMutationId !== snapshotMarkers.maxMutationId ||
			current.maxMemoryMutationId !== snapshotMarkers.maxMemoryMutationId ||
			current.projectIdentity !== snapshotMarkers.projectIdentity ||
			// Inert today (both harnesses pin sessionFactsVersion to 0 — facts are
			// retired in v2), but kept for structural parity with OpenCode
			// materializeM0 so the two stale checks can't silently drift if either
			// harness ever revives the field.
			current.sessionFactsVersion !== snapshotMarkers.sessionFactsVersion ||
			current.upgradeState !== snapshotMarkers.upgradeState;
		if (stale) {
			writer.rollback();
			throw new PiMaterializeContentionError("snapshot changed before persist");
		}
		steps.mark("staleCheck");
		const m1Render = renderM1PiWithMetadata(
			state,
			db,
			snapshotMarkers,
			renderedMemoryIds,
		);
		const m1Bytes = Buffer.from(m1Render.text, "utf8");
		const visibleMemoryIds = [
			...new Set([...renderedMemoryIds, ...m1Render.renderedMemoryIds]),
		];
		const visibleIdsJson = JSON.stringify(visibleMemoryIds);
		steps.mark("m1Render");
		persistCachedM0(db, state.sessionId, {
			m0Bytes,
			muralDataUrl: frozenMuralDataUrl,
			muralHash: frozenMuralHash,
			projectMemoryEpoch: snapshotMarkers.projectMemoryEpoch,
			workspaceFingerprint: snapshotMarkers.workspaceFingerprint,
			projectUserProfileVersion: snapshotMarkers.projectUserProfileVersion,
			maxCompartmentSeq: snapshotMarkers.maxCompartmentSeq,
			maxMemoryId: snapshotMarkers.maxMemoryId,
			maxMutationId: snapshotMarkers.maxMutationId,
			maxMemoryMutationId: snapshotMarkers.maxMemoryMutationId,
			m1Bytes,
			projectDocsHash: snapshotMarkers.projectDocsHash,
			materializedAt: snapshotMarkers.materializedAt,
			sessionFactsVersion: snapshotMarkers.sessionFactsVersion,
			upgradeState: upgradeIdentity,
			systemHash: snapshotMarkers.systemHash,
			modelKey: snapshotMarkers.modelKey,
			projectIdentity: snapshotMarkers.projectIdentity,
		});
		// The session's applied tuple commits with the bytes it describes. Every
		// agent fragment up to this writer's watermark is already in the rows this
		// fold rendered, so later SOFT passes append only newer fragments.
		const memoriesById = new Map(
			[...(frozen.muralPool?.memories ?? []), ...snapshotMemories].map(
				(memory) => [memory.id, memory] as const,
			),
		);
		const pick = (ids: readonly number[] | undefined) =>
			(ids ?? []).flatMap((id) => {
				const memory = memoriesById.get(id);
				return memory ? [memory] : [];
			});
		const cueIds =
			mural?.enabled && mural.supportsVision && mural.dataUrl
				? mural.cueMemoryIds
				: [];
		writeHardProjection(db, {
			sessionId: state.sessionId,
			projectPath: memoryProjectPath(state),
			m0Text: m0,
			hardMemoryBlock: serializeHardMemoryBlock(m1Render.hardMemory),
			fragmentWatermark: maxAgentFragmentId(db, state.sessionId),
			revisions: readMemoryRevisions(db, [
				...renderedMemoryIds,
				...(cueIds ?? []),
				...m1Render.deltaMemories.map((memory) => memory.id),
			]),
			textMemories: pick(renderedMemoryIds),
			cueMemories: pick(cueIds),
			deltaMemories: m1Render.deltaMemories,
		});
		steps.mark("persistCachedM0");
		// Persist the rendered-memory identity in the SAME transaction as the m[0]
		// snapshot (parity with OpenCode materializeM0). `memory_block_ids` /
		// `memory_block_count` are otherwise written only by the dead legacy v1
		// path, so they'd stay frozen at the last legacy value — wrong sidebar
		// "Injected" count AND a stale ctx_search hide-already-visible filter after
		// any memory change (e.g. migration delete+reinserts with new ids).
		writeSessionMetaCollection(
			db,
			state.sessionId,
			"memory_block_ids",
			visibleIdsJson,
		);
		db.prepare(
			"UPDATE session_meta SET memory_block_count = ?, cached_m0_last_baseline_end_message_id = ?, cached_m0_score_selection_watermark = ? WHERE session_id = ?",
		).run(
			visibleMemoryIds.length,
			snapshotMarkers.lastBaselineEndMessageId,
			snapshotMarkers.scoreSelectionWatermark ?? 0,
			state.sessionId,
		);

		// Persist the frozen trim boundary INSIDE the materialize transaction,
		// BEFORE COMMIT. If written after COMMIT, a crash in the window leaves a
		// fresh m[0]/maxCompartmentSeq paired with a stale (or null) boundary, so
		// the next pass trims against the wrong point (under/over-trim). Atomic
		// with the m[0] bytes + markers + m[1] bytes is the only correct placement.
		steps.mark("sessionMeta");
		if (commitFold) {
			// As injectM0M1Pi serves it: m[0] keeps its mural block only when the fold
			// resolved a mural, and the image goes with it when its URL parses.
			const muralWire =
				m0.includes("<memory-mural>") && frozenMuralDataUrl
					? frozenMuralDataUrl
					: null;
			commitFold(db, {
				m0Text: muralWire ? m0 : stripMemoryMuralBlock(m0),
				m1Text: m1Render.text,
				muralDataUrl:
					muralWire && PI_IMAGE_DATA_URL_PREFIX.test(muralWire)
						? muralWire
						: null,
			});
			steps.mark("onFoldCommit");
		}
		raiseForHeadWrite(db, state.sessionId, headBefore);
		if (nested) writer.commit();
		else db.exec("COMMIT");
		steps.mark("commit");
		logSlowWriteTransaction(
			"pi_materialize_cache",
			transactionStartedAt,
			undefined,
			performance.now(),
			steps.durations,
		);
		rememberPiMuralPayload(
			state.sessionId,
			frozenMuralDataUrl,
			frozenMuralHash,
		);
		return {
			m0,
			m1: m1Render.text,
			snapshotMarkers,
			renderedMemoryIds,
		};
	} catch (error) {
		try {
			writer.rollback();
		} catch {
			// already rolled back
		}
		throw error;
	}
}

/** Retry materializeM0Pi on contention (parity with OpenCode materializeWithRetry). */
export function materializeM0PiWithRetry(
	state: PiM0M1State,
	db: ContextDatabase,
	maxRetries = 3,
	passSnapshot?: PiM0M1PassSnapshot,
): {
	m0: string;
	m1: string;
	snapshotMarkers: PiM0SnapshotMarkers;
	renderedMemoryIds: number[];
} {
	let lastError: PiMaterializeContentionError | null = null;
	let currentSnapshot = passSnapshot;
	for (let attempt = 0; attempt < maxRetries; attempt++) {
		try {
			return materializeM0Pi(state, db, currentSnapshot);
		} catch (error) {
			if (!(error instanceof PiMaterializeContentionError)) throw error;
			lastError = error;
			// The lock-time marker CAS is the publish-sequence invalidation signal.
			// Refresh only after it proves the pass snapshot stale; keep the same docs
			// bytes because the CAS compared their canonical hash under the lock.
			currentSnapshot = createPiM0M1PassSnapshot({
				db,
				sessionId: state.sessionId,
				compactionOff: state.compactionOff === true,
				projectDocs: currentSnapshot?.projectDocs,
			});
		}
	}
	throw (
		lastError ??
		new PiMaterializeContentionError("materialization contention exhausted")
	);
}

function renderMemoryUpdatesBlockPi(args: {
	db: ContextDatabase;
	projectPath: string;
	workspace: WorkspaceRenderContext;
	afterId: number;
	renderedMemoryIds: readonly number[];
	eligibleMemoryIds: ReadonlySet<number>;
}): { block: string; count: number; forcedMemoryIds: number[] } {
	const renderedIds = new Set(args.renderedMemoryIds);
	const mutations = args.workspace.isWorkspaced
		? getMemoryMutationsForRenderByProjects(
				args.db,
				args.workspace.expandedIdentities,
				args.afterId,
				args.renderedMemoryIds,
			)
		: getMemoryMutationsForRender(
				args.db,
				args.projectPath,
				args.afterId,
				args.renderedMemoryIds,
			);
	if (mutations.length === 0) {
		return { block: "", count: 0, forcedMemoryIds: [] };
	}

	const forcedIds = new Set<number>();
	const lines = [
		"These memories changed since the snapshot below — trust these:",
	];
	for (const mutation of mutations) {
		if (mutation.mutationType === "superseded") {
			const replacementId = mutation.supersededById;
			if (
				replacementId !== null &&
				!renderedIds.has(replacementId) &&
				args.eligibleMemoryIds.has(replacementId)
			) {
				forcedIds.add(replacementId);
			}
			if (!renderedIds.has(mutation.targetMemoryId)) continue;
			if (replacementId !== null && args.eligibleMemoryIds.has(replacementId)) {
				lines.push(
					`  <superseded id="${mutation.targetMemoryId}" by="${replacementId}"/>`,
				);
			} else {
				lines.push(`  <removed id="${mutation.targetMemoryId}"/>`);
			}
			continue;
		}

		if (!renderedIds.has(mutation.targetMemoryId)) {
			if (
				mutation.visibilityChanged &&
				args.eligibleMemoryIds.has(mutation.targetMemoryId)
			) {
				forcedIds.add(mutation.targetMemoryId);
			}
			continue;
		}
		if (!args.eligibleMemoryIds.has(mutation.targetMemoryId)) {
			lines.push(`  <removed id="${mutation.targetMemoryId}"/>`);
			continue;
		}
		if (mutation.visibilityChanged && mutation.newContent === null) continue;
		if (mutation.mutationType === "update") {
			const categoryAttr =
				mutation.category && mutation.category !== "__mc_visibility__"
					? ` category="${escapeXmlAttr(mutation.category)}"`
					: "";
			lines.push(
				`  <updated id="${mutation.targetMemoryId}"${categoryAttr}>${escapeXmlContent(mutation.newContent ?? "")}</updated>`,
			);
			continue;
		}
		lines.push(`  <removed id="${mutation.targetMemoryId}"/>`);
	}

	const forcedMemoryIds = [...forcedIds]
		.sort((left, right) => left - right)
		.slice(0, MAX_FORCED_MEMORIES_PER_DELTA);
	if (lines.length === 1) return { block: "", count: 0, forcedMemoryIds };
	return {
		block: `<memory-updates>\n${lines.join("\n")}\n</memory-updates>`,
		count: lines.length - 1,
		forcedMemoryIds,
	};
}

interface RenderM1PiResult {
	text: string;
	memoryUpdateCount: number;
	renderedMemoryIds: number[];
	/**
	 * Tokens of this m[1] without its <memory-updates> block. The refold backstop
	 * measures this surface, so memory corrections never authorize a HARD fold.
	 */
	pressureTokens: number;
	/** The memory blocks this render produced, which later SOFT passes replay. */
	hardMemory: HardMemoryBlock;
	/** Rows admitted to <new-memories>. */
	deltaMemories: Memory[];
}

/** Wrap m[1] sections exactly as the HARD and SOFT renderers both do. */
function wrapM1SectionsPi(
	state: PiM0M1State,
	sections: readonly string[],
): string {
	if (sections.length === 0) return PI_M1_PLACEHOLDER;
	// Join with "\n" (single newline) to match OpenCode renderM1 exactly — the
	// m[1] delta bytes must be identical across harnesses.
	return state.compactionOff
		? `<knowledge-updates>\n${sections.join("\n")}\n</knowledge-updates>`
		: `<session-history-since>\n${sections.join("\n")}\n</session-history-since>`;
}

/** Tokens of the m[1] surface the refold backstop measures (no memory corrections). */
function pressureTokensPi(
	state: PiM0M1State,
	sections: readonly string[],
): number {
	const text = wrapM1SectionsPi(state, sections);
	return text === PI_M1_PLACEHOLDER ? 0 : estimateTokens(text);
}

/** New compartments past the m[0] watermark, at full fidelity. */
function renderNewCompartmentsSectionPi(
	state: PiM0M1State,
	db: ContextDatabase,
	markers: PiM0SnapshotMarkers,
	compartmentsOverride?: readonly PiCompartment[],
): string {
	const newCompartments = (
		compartmentsOverride ?? getRenderableCompartmentsPi(db, state)
	).filter(
		(compartment) =>
			compartment.sequence > markers.maxCompartmentSeq &&
			!isNoContentCompartment(compartment),
	);
	if (newCompartments.length === 0) return "";
	// New compartments are newest deltas → always render at P1 (full fidelity).
	const body = newCompartments
		.map((compartment) => renderCompartmentAtTier(compartment, 1))
		.join("\n\n");
	return `<new-compartments>\n${body}\n</new-compartments>`;
}

/**
 * new-user-profile delta: when the global user-profile version advanced since
 * this m[0] baseline was materialized, surface the current profile under a
 * <new-user-profile> wrapper so freshly promoted user memories reach the agent
 * in m[1] before the next m[0] materialization folds them into the baseline.
 * Trimmed to 25% of the user-profile budget (matches OpenCode renderM1).
 */
function renderNewUserProfileSectionPi(
	state: PiM0M1State,
	db: ContextDatabase,
	markers: PiM0SnapshotMarkers,
): string {
	const currentUserProfileVersion =
		getProjectState(db, GLOBAL_USER_PROFILE_PROJECT_PATH)
			?.projectUserProfileVersion ?? 0;
	if (
		state.memoryEnabled === false ||
		currentUserProfileVersion === markers.projectUserProfileVersion
	)
		return "";
	const profileBudget =
		state.userProfileBudgetTokens ?? DEFAULT_USER_PROFILE_BUDGET_TOKENS;
	const trimmedProfile = trimUserMemoriesToBudget(
		safeGetActiveUserMemoriesPi(db),
		Math.max(1, Math.floor(profileBudget * 0.25)),
	);
	return renderUserProfileBlock(db, "new-user-profile", trimmedProfile);
}

/**
 * An authorized delta refresh replays frozen memory blocks and corrections.
 * Only this session's agent fragments and dashboard log payloads can append
 * corrections (composeSoftMemoryUpdates, shared with OpenCode); automated
 * writers and other agents still wait for a baseline rebuild.
 */
function renderSoftM1Pi(
	state: PiM0M1State,
	db: ContextDatabase,
	markers: PiM0SnapshotMarkers,
	projection: AppliedProjection,
	m0Text: string,
	compartments: readonly PiCompartment[],
	renderedMemoryIds: readonly number[],
): { result: RenderM1PiResult; projection: AppliedProjection } {
	const compartmentsSection = renderNewCompartmentsSectionPi(
		state,
		db,
		markers,
		compartments,
	);
	const profileSection = renderNewUserProfileSectionPi(state, db, markers);
	const hard = parseHardMemoryBlock(projection.hardMemoryBlock);
	const sectionsWith = (updatesBlock: string) =>
		[
			updatesBlock,
			compartmentsSection,
			hard.newMemories,
			profileSection,
		].filter((section) => section.length > 0);
	const pressureTokens = pressureTokensPi(state, sectionsWith(""));
	const memory =
		state.memoryEnabled === false
			? {
					// Memory off appends nothing new; what was already served stays.
					block: renderMemoryUpdatesFromLines([
						...hard.updateLines,
						...projection.committed.flatMap((fragment) => fragment.lines),
					]),
					projection,
				}
			: composeSoftMemoryUpdates({
					db,
					sessionId: state.sessionId,
					projectPath: memoryProjectPath(state),
					dashboardAfterId: markers.maxMemoryMutationId,
					baselineMemoryIds: renderedMemoryIds,
					maxMemoryId: markers.maxMemoryId,
					projection,
					memoryBudgetTokens:
						state.injectionBudgetTokens ?? DEFAULT_MEMORY_BUDGET_TOKENS,
					historyBudgetTokens:
						state.historyBudgetTokens ?? DEFAULT_HISTORY_BUDGET_TOKENS,
					independentTokens: pressureTokens,
					m0Tokens: () => estimateTokens(m0Text),
				});
	return {
		result: {
			text: wrapM1SectionsPi(state, sectionsWith(memory.block)),
			memoryUpdateCount: memoryUpdatesLines(memory.block).length,
			renderedMemoryIds: [],
			pressureTokens,
			hardMemory: hard,
			deltaMemories: [],
		},
		projection: memory.projection,
	};
}

function renderM1PiWithMetadata(
	state: PiM0M1State,
	db: ContextDatabase,
	markers: PiM0SnapshotMarkers,
	renderedMemoryIds: readonly number[],
	// The compartment set the CALLER will use to advance the persisted trim
	// boundary. When provided, the new-compartments filter renders from this
	// exact set instead of a fresh live read — so a compartment can never be
	// rendered into m[1] while the boundary advances from a different (older)
	// snapshot, which would leave its raw messages in the tail too (duplication).
	// Omitted by callers that don't advance the boundary (e.g. renderM1Pi probe).
	compartmentsOverride?: readonly PiCompartment[],
): RenderM1PiResult {
	const sections: string[] = [];
	const workspace = resolveWorkspaceRenderContextPi(state, db);

	const memPath = memoryProjectPath(state);
	const eligibleMemories = memPath
		? workspace.isWorkspaced
			? getMemoriesByProjects(
					db,
					workspace.expandedIdentities,
					["active", "permanent"],
					markers.materializedAt,
					workspace.ownIdentities,
					workspace.shareCategories,
				)
			: getMemoriesByProject(
					db,
					memPath,
					["active", "permanent"],
					markers.materializedAt,
				)
		: [];
	const eligibleMemoryIds = new Set(
		eligibleMemories.map((memory) => memory.id),
	);
	const memoryUpdates = memPath
		? renderMemoryUpdatesBlockPi({
				db,
				projectPath: memPath,
				workspace,
				afterId: markers.maxMemoryMutationId,
				renderedMemoryIds,
				eligibleMemoryIds,
			})
		: { block: undefined as string | undefined, count: 0, forcedMemoryIds: [] };
	if (memoryUpdates.block) sections.push(memoryUpdates.block);

	const compartmentsSection = renderNewCompartmentsSectionPi(
		state,
		db,
		markers,
		compartmentsOverride,
	);
	if (compartmentsSection) sections.push(compartmentsSection);

	const forcedMemoryIds = new Set(memoryUpdates.forcedMemoryIds);
	const newMemories = eligibleMemories.filter(
		(memory) =>
			memory.id > markers.maxMemoryId && !forcedMemoryIds.has(memory.id),
	);
	// Trim ordinary new memories to 25% of the budget, but always include eligible
	// memories referenced by a supersede operation. Such a replacement may have an
	// ID at or below the first marker's maximum while still not appearing in the
	// memories already rendered.
	const memoryBudget =
		state.injectionBudgetTokens ?? DEFAULT_MEMORY_BUDGET_TOKENS;
	const memoryRenderOptions: MemoryRenderOptions = {
		sourceNameByMemoryId: sourceNamesForPiMemories({
			memories: eligibleMemories,
			projectPath: memPath,
			workspace,
		}),
	};
	const trimmedNewMemories = trimMemoriesToBudgetV2(
		state.sessionId,
		newMemories,
		Math.max(1, Math.floor(memoryBudget * 0.25)),
		memoryRenderOptions,
	).renderOrder;
	const deltaMemories = [
		...trimmedNewMemories,
		...eligibleMemories.filter((memory) => forcedMemoryIds.has(memory.id)),
	];
	const newMemoriesBlock = renderMemoryBlockV2(
		deltaMemories,
		"new-memories",
		memoryRenderOptions,
	);
	if (newMemoriesBlock) sections.push(newMemoriesBlock);

	const profileSection = renderNewUserProfileSectionPi(state, db, markers);
	if (profileSection) sections.push(profileSection);

	return {
		text: wrapM1SectionsPi(state, sections),
		memoryUpdateCount: memoryUpdates.count,
		renderedMemoryIds: newMemoriesBlock
			? deltaMemories.map((memory) => memory.id)
			: [],
		pressureTokens: pressureTokensPi(
			state,
			sections.filter((section) => section !== memoryUpdates.block),
		),
		hardMemory: {
			updateLines: memoryUpdatesLines(memoryUpdates.block ?? ""),
			newMemories: newMemoriesBlock,
		},
		deltaMemories: newMemoriesBlock ? deltaMemories : [],
	};
}

export function renderM1Pi(
	state: PiM0M1State,
	db: ContextDatabase,
	markers: PiM0SnapshotMarkers,
	renderedMemoryIds: readonly number[] = [],
): string {
	return renderM1PiWithMetadata(state, db, markers, renderedMemoryIds).text;
}

export interface CachedPiM0M1Row {
	cached_m0_score_selection_watermark: number;
	cached_m0_bytes: Buffer | Uint8Array | null;
	cached_m0_mural_data_url: string | null;
	cached_m0_mural_hash: string | null;
	cached_m1_bytes: Buffer | Uint8Array | null;
	cached_m0_project_memory_epoch: number | null;
	cached_m0_workspace_fingerprint: string | null;
	cached_m0_project_user_profile_version: number | null;
	cached_m0_max_compartment_seq: number | null;
	cached_m0_max_memory_id: number | null;
	cached_m0_max_mutation_id: number | null;
	cached_m0_max_memory_mutation_id: number | null;
	cached_m0_project_docs_hash: string | null;
	cached_m0_materialized_at: number | null;
	cached_m0_session_facts_version: number | null;
	cached_m0_upgrade_state: string | null;
	cached_m0_system_hash: string | null;
	cached_m0_model_key: string | null;
	cached_m0_project_identity: string | null;
	cached_m0_last_baseline_end_message_id: string | null;
	cached_trim_partial: number;
	memory_block_ids: string | null;
}

function toCachedBuffer(value: Buffer | Uint8Array): Buffer {
	return Buffer.isBuffer(value)
		? value
		: Buffer.from(value.buffer, value.byteOffset, value.byteLength);
}

function bufferEqualsNullable(
	left: Buffer | Uint8Array | null,
	right: Buffer | Uint8Array | null,
): boolean {
	if (left === null || right === null) return left === right;
	return toCachedBuffer(left).equals(toCachedBuffer(right));
}

function parseMemoryBlockIds(raw: string | null): number[] {
	if (!raw) return [];
	try {
		const parsed = JSON.parse(raw) as unknown;
		if (!Array.isArray(parsed)) return [];
		return parsed.filter((value): value is number => typeof value === "number");
	} catch {
		return [];
	}
}

function readCachedPiM0M1Row(
	db: ContextDatabase,
	sessionId: string,
): CachedPiM0M1Row | null {
	// One statement reads the row and its memory-block ids from the same snapshot,
	// so no transaction is needed to keep them coherent. The statement text is fixed
	// per connection; compile it once rather than on every pass.
	return (sessionPayloadStatement(
		db,
		`SELECT ${sessionRenderCacheSelect("cached_m0_bytes")},
			    cached_m0_score_selection_watermark,
			    ${sessionRenderCacheSelect("cached_m0_mural_data_url")},
			    cached_m0_mural_hash,
			    ${sessionRenderCacheSelect("cached_m1_bytes")},
			    cached_m0_project_memory_epoch,
			    cached_m0_workspace_fingerprint,
			    cached_m0_project_user_profile_version,
			    cached_m0_max_compartment_seq,
			    cached_m0_max_memory_id,
			    cached_m0_max_mutation_id,
			    cached_m0_max_memory_mutation_id,
			    cached_m0_project_docs_hash,
			    cached_m0_materialized_at,
			    cached_m0_session_facts_version,
			    ${sessionRenderCacheSelect("cached_m0_upgrade_state")},
			    ${CACHED_TRIM_PARTIAL_SQL} AS cached_trim_partial,
			    cached_m0_system_hash,
			    cached_m0_model_key,
			    cached_m0_project_identity,
			    cached_m0_last_baseline_end_message_id,
			    ${sessionMetaCollectionSelect("memory_block_ids", "memory_block_ids", db)}
			FROM session_meta
			  WHERE session_id = ?`,
	).get(sessionId) ?? null) as CachedPiM0M1Row | null;
}

export interface PiM0M1PassSnapshot {
	sessionMeta: ReturnType<typeof getOrCreateSessionMeta>;
	compartments: PiCompartment[];
	projectDocs?: ReturnType<typeof readProjectDocsCanonical>;
	cachedRow: CachedPiM0M1Row | null;
	/** Highest publish sequence observed when this context pass began. */
	compartmentSequence: number;
}

export function createPiM0M1PassSnapshot(args: {
	db: ContextDatabase;
	sessionId: string;
	compactionOff: boolean;
	sessionMeta?: ReturnType<typeof getOrCreateSessionMeta>;
	compartments?: readonly PiCompartment[];
	projectDocs?: ReturnType<typeof readProjectDocsCanonical>;
}): PiM0M1PassSnapshot {
	const compartments = args.compactionOff
		? []
		: args.compartments
			? [...args.compartments]
			: getCompartments(args.db, args.sessionId);
	return {
		sessionMeta: args.sessionMeta ?? readSessionMeta(args.db, args.sessionId),
		compartments,
		projectDocs: args.projectDocs,
		cachedRow: readCachedPiM0M1Row(args.db, args.sessionId),
		compartmentSequence:
			compartments.at(-1)?.sequence ?? EMPTY_MAX_COMPARTMENT_SEQ,
	};
}

function markersFromCachedPiRow(
	row: CachedPiM0M1Row,
	compartmentsForNormalization: readonly PiCompartment[],
): PiM0SnapshotMarkers | null {
	if (!row.cached_m0_bytes) return null;
	const cachedUpgradeIdentity = decodeCachedM0UpgradeIdentity(
		row.cached_m0_upgrade_state,
	);
	if (row.cached_m0_project_memory_epoch === null) return null;
	if (row.cached_m0_project_user_profile_version === null) return null;
	if (row.cached_m0_max_compartment_seq === null) return null;
	if (row.cached_m0_max_memory_id === null) return null;
	if (row.cached_m0_max_mutation_id === null) return null;
	if (row.cached_m0_max_memory_mutation_id === null) return null;
	if (row.cached_m0_session_facts_version === null) return null;
	if (row.cached_m0_materialized_at === null) return null;
	if (row.cached_m0_upgrade_state === null) return null;
	return {
		maxCompartmentSeq: normalizeCachedMaxCompartmentSeq(
			row.cached_m0_max_compartment_seq,
			compartmentsForNormalization,
		),
		maxMemoryId: row.cached_m0_max_memory_id,
		maxMutationId: row.cached_m0_max_mutation_id,
		maxMemoryMutationId: row.cached_m0_max_memory_mutation_id,
		projectMemoryEpoch: row.cached_m0_project_memory_epoch,
		workspaceFingerprint: row.cached_m0_workspace_fingerprint,
		projectUserProfileVersion: row.cached_m0_project_user_profile_version,
		projectDocsHash: row.cached_m0_project_docs_hash ?? "",
		materializedAt: row.cached_m0_materialized_at,
		scoreSelectionWatermark: row.cached_m0_score_selection_watermark ?? 0,
		sessionFactsVersion: row.cached_m0_session_facts_version,
		upgradeState: cachedUpgradeIdentity.upgradeState ?? "",
		compartmentRenderEpoch: cachedUpgradeIdentity.compartmentRenderEpoch,
		memoryRenderEpoch: cachedUpgradeIdentity.memoryRenderEpoch,
		lastBaselineEndMessageId:
			typeof row.cached_m0_last_baseline_end_message_id === "string" &&
			row.cached_m0_last_baseline_end_message_id.length > 0
				? row.cached_m0_last_baseline_end_message_id
				: null,
		lastBaselineEndPartial: row.cached_trim_partial === 1,
		systemHash: row.cached_m0_system_hash ?? "",
		modelKey: row.cached_m0_model_key ?? "",
		projectIdentity: row.cached_m0_project_identity ?? null,
		muralEnabled: cachedUpgradeIdentity.muralEnabled ?? false,
		renderBudgetIdentity: cachedUpgradeIdentity.renderBudgetIdentity ?? "",
		renderedBudgets: cachedUpgradeIdentity.renderedBudgets,
	};
}

function cachedPiRowMatchesSnapshot(args: {
	row: CachedPiM0M1Row;
	m0Bytes: Buffer;
	markers: PiM0SnapshotMarkers;
	compartmentsForNormalization: readonly PiCompartment[];
}): boolean {
	const rowMarkers = markersFromCachedPiRow(
		args.row,
		args.compartmentsForNormalization,
	);
	if (!rowMarkers) return false;
	return (
		bufferEqualsNullable(args.row.cached_m0_bytes, args.m0Bytes) &&
		rowMarkers.projectMemoryEpoch === args.markers.projectMemoryEpoch &&
		rowMarkers.projectUserProfileVersion ===
			args.markers.projectUserProfileVersion &&
		rowMarkers.maxCompartmentSeq === args.markers.maxCompartmentSeq &&
		rowMarkers.maxMemoryId === args.markers.maxMemoryId &&
		rowMarkers.maxMutationId === args.markers.maxMutationId &&
		rowMarkers.maxMemoryMutationId === args.markers.maxMemoryMutationId &&
		// Project-docs hash is inert for CAS decisions: byte-different m[0] rows
		// fail the buffer compare above, while hash-only drift with identical bytes
		// must still refresh m[1] against the current cached prefix.
		rowMarkers.materializedAt === args.markers.materializedAt &&
		rowMarkers.sessionFactsVersion === args.markers.sessionFactsVersion &&
		(rowMarkers.upgradeState ?? null) === (args.markers.upgradeState ?? null) &&
		rowMarkers.compartmentRenderEpoch === args.markers.compartmentRenderEpoch &&
		// HARD-bust markers (parity with OpenCode cachedRowMatchesState): a sibling
		// that re-materialized under a new system/tool/model identity must invalidate
		// this process's cached row so the soft-refresh CAS adopts the sibling's m[0].
		(rowMarkers.systemHash ?? "") === (args.markers.systemHash ?? "") &&
		piModelRefToCanonical(rowMarkers.modelKey ?? "") ===
			piModelRefToCanonical(args.markers.modelKey ?? "") &&
		(rowMarkers.projectIdentity ?? null) ===
			(args.markers.projectIdentity ?? null) &&
		// Workspace fingerprint (parity with OpenCode cachedRowMatchesState):
		// projectMemoryEpoch above only tracks THIS session's own project, but a
		// FOREIGN member's epoch bump changes the workspace fingerprint without
		// touching this session's epoch. Without this compare, a sibling row
		// materialized under different workspace membership would pass the CAS and
		// be adopted with the wrong union baseline.
		(rowMarkers.workspaceFingerprint ?? null) ===
			(args.markers.workspaceFingerprint ?? null)
	);
}

function decodeCachedM1(row: CachedPiM0M1Row, sessionId: string): string {
	if (!row.cached_m1_bytes) {
		throw new PiMaterializeContentionError(
			`missing cached m[1] for ${sessionId}`,
		);
	}
	return decodeCachedM0(row.cached_m1_bytes) ?? PI_M1_PLACEHOLDER;
}

function applyCachedPiRow(args: {
	row: CachedPiM0M1Row;
	state: PiM0M1State;
	compartmentsForNormalization: readonly PiCompartment[];
}): { m0: string; m1: string; markers: PiM0SnapshotMarkers } {
	const markers = markersFromCachedPiRow(
		args.row,
		args.compartmentsForNormalization,
	);
	const m0 = decodeCachedM0(args.row.cached_m0_bytes);
	if (!m0 || !markers || !args.row.cached_m1_bytes) {
		throw new PiMaterializeContentionError(
			`invalid cached m[0]/m[1] for ${args.state.sessionId}`,
		);
	}
	rememberPiMuralPayload(
		args.state.sessionId,
		args.row.cached_m0_mural_data_url,
		args.row.cached_m0_mural_hash,
	);
	return {
		m0,
		m1: decodeCachedM1(args.row, args.state.sessionId),
		markers,
	};
}

function replayCachedM1Pi(
	db: ContextDatabase,
	state: PiM0M1State,
	compartmentsForNormalization: readonly PiCompartment[],
	rowOverride?: CachedPiM0M1Row | null,
): { m0: string; m1: string; markers: PiM0SnapshotMarkers } {
	const row =
		rowOverride === undefined
			? readCachedPiM0M1Row(db, state.sessionId)
			: rowOverride;
	if (!row) {
		throw new PiMaterializeContentionError(
			`missing cached m[0]/m[1] for ${state.sessionId}`,
		);
	}
	return applyCachedPiRow({ row, state, compartmentsForNormalization });
}

function softRefreshCachedM1Pi(args: {
	state: PiM0M1State;
	db: ContextDatabase;
	m0Bytes: Buffer;
	markers: PiM0SnapshotMarkers;
	compartmentsForNormalization: readonly PiCompartment[];
}): {
	m0: string;
	m1: string;
	markers: PiM0SnapshotMarkers;
	/** Tokens of the refreshed m[1] without memory corrections; null for a replay. */
	pressureTokens: number | null;
	recomputed: boolean;
	wrapupPublicationUnconfirmed?: boolean;
} {
	const steps = new WriteTransactionSteps();
	args.state.beforeCacheCommitForTest?.();
	const nested = isSqliteTransactionOpen(args.db);
	if (!nested) args.db.exec("BEGIN IMMEDIATE");
	const writer = beginPrefixWrite(args.db, nested);
	const transactionStartedAt = performance.now();
	steps.reset();
	try {
		const headBefore = readStoredHead(args.db, args.state.sessionId);
		const row = readCachedPiM0M1Row(args.db, args.state.sessionId);
		if (
			!row ||
			!cachedPiRowMatchesSnapshot({
				row,
				m0Bytes: args.m0Bytes,
				markers: args.markers,
				compartmentsForNormalization: args.compartmentsForNormalization,
			})
		) {
			writer.rollback();
			const sibling = readCachedPiM0M1Row(args.db, args.state.sessionId);
			if (!sibling) {
				throw new PiMaterializeContentionError(
					`missing sibling cached m[0]/m[1] for ${args.state.sessionId}`,
				);
			}
			const siblingCompartments = getRenderableCompartmentsPi(
				args.db,
				args.state,
			);
			const replayed = applyCachedPiRow({
				row: sibling,
				state: args.state,
				compartmentsForNormalization: siblingCompartments,
			});
			return {
				...replayed,
				pressureTokens: null,
				recomputed: false,
				wrapupPublicationUnconfirmed:
					args.state.skipPressureRefold === true &&
					!cachedHistoryCoversLatestCompartment(
						siblingCompartments,
						replayed.markers.maxCompartmentSeq,
						replayed.markers.lastBaselineEndMessageId,
					),
			};
		}

		steps.mark("staleCheck");
		const markers = markersFromCachedPiRow(
			row,
			args.compartmentsForNormalization,
		);
		if (!markers)
			throw new PiMaterializeContentionError(
				`invalid cached m[0] markers for ${args.state.sessionId}`,
			);
		// Read the delta and its trim boundary together under the writer. A pass
		// snapshot taken before admission may have stale in-place history ranges.
		const compartments = getRenderableCompartmentsPi(args.db, args.state);
		const renderedM0Ids = readCachedM0MemoryIds(
			row.cached_m0_upgrade_state,
			parseMemoryBlockIds(row.memory_block_ids),
			markers.maxMemoryId,
		);
		const m0Text = decodeCachedM0(row.cached_m0_bytes) ?? "";
		const softState = {
			...args.state,
			projectIdentity: markers.projectIdentity ?? "",
			memoryEnabled:
				markers.projectIdentity !== null && args.state.memoryEnabled !== false,
		};
		const projectPath = memoryProjectPath(softState);
		// A cached pair with no applied tuple for these m[0] bytes (written before
		// projections existed) replays its own cached memory blocks; nothing is
		// reconstructed from memory rows.
		const projection =
			readAppliedProjection(
				args.db,
				args.state.sessionId,
				projectPath,
				m0Text,
			) ??
			legacyProjectionFromCachedM1(
				args.db,
				args.state.sessionId,
				projectPath,
				decodeCachedM0(row.cached_m1_bytes) ?? "",
			);
		const soft = renderSoftM1Pi(
			softState,
			args.db,
			markers,
			projection,
			m0Text,
			compartments,
			renderedM0Ids,
		);
		const rendered = soft.result;
		const m1Bytes = Buffer.from(rendered.text, "utf8");
		// Ids shown in full: the served manifest, plus agent fragments shown in full.
		const visibleMemoryIds = [
			...new Set([
				...parseMemoryBlockIds(row.memory_block_ids),
				...renderedM0Ids,
				...soft.projection.committed.flatMap((fragment) =>
					fragment.visibleTexts.map((shown) => shown.id),
				),
			]),
		];
		const visibleIdsJson = JSON.stringify(visibleMemoryIds);
		const latest = compartments.at(-1);
		const advancedBoundary =
			latest?.endMessageId && latest.endMessageId.length > 0
				? latest.endMessageId
				: markers.lastBaselineEndMessageId;
		steps.mark("m1Render");

		args.db
			.transaction(() => {
				writeSessionRenderCache(
					args.db,
					args.state.sessionId,
					"cached_m1_bytes",
					m1Bytes,
				);
				writeSessionMetaCollection(
					args.db,
					args.state.sessionId,
					"memory_block_ids",
					visibleIdsJson,
				);
				writeSessionRenderCache(
					args.db,
					args.state.sessionId,
					"cached_m0_upgrade_state",
					withCachedM0MemoryIds(row.cached_m0_upgrade_state, renderedM0Ids),
				);
				args.db
					.prepare(
						`UPDATE session_meta SET cached_m0_last_baseline_end_message_id = ?,
				 memory_block_count = ? WHERE session_id = ?`,
					)
					.run(advancedBoundary, visibleMemoryIds.length, args.state.sessionId);
			})
			.immediate();
		writeSoftProjection(args.db, {
			sessionId: args.state.sessionId,
			projectPath,
			m0Text,
			projection: soft.projection,
		});
		steps.mark("sessionMeta");
		raiseForHeadWrite(args.db, args.state.sessionId, headBefore);
		if (nested) writer.commit();
		else args.db.exec("COMMIT");
		steps.mark("commit");
		logSlowWriteTransaction(
			"pi_soft_refresh_cache",
			transactionStartedAt,
			undefined,
			performance.now(),
			steps.durations,
		);
		return {
			m0: decodeCachedM0(row.cached_m0_bytes) ?? "",
			m1: rendered.text,
			markers: {
				...markers,
				lastBaselineEndMessageId: advancedBoundary,
				lastBaselineEndPartial: latest?.endMessageId
					? isPartialBoundary(compartments, advancedBoundary)
					: markers.lastBaselineEndPartial,
			},
			pressureTokens: rendered.pressureTokens,
			recomputed: true,
		};
	} catch (error) {
		try {
			writer.rollback();
		} catch {
			// already rolled back
		}
		throw error;
	}
}

function findCompartmentBoundaryForSnapshot(
	markers: PiM0SnapshotMarkers,
): string | null {
	if (markers.maxCompartmentSeq < 0) return null;
	return markers.lastBaselineEndMessageId;
}

function resolveRenderedCompartmentBoundary(
	compartments: readonly PiCompartment[],
	boundaryId: string | null,
): PiRenderedCompartmentBoundary {
	if (!boundaryId) return { endMessageId: null, ordinal: null };
	const boundary = compartments.find(
		(compartment) => compartment.endMessageId === boundaryId,
	);
	if (boundary?.endBlockIndex != null)
		return { endMessageId: null, ordinal: null };
	return {
		endMessageId: boundaryId,
		ordinal:
			typeof boundary?.endMessage === "number" ? boundary.endMessage : null,
	};
}

function prependM0M1Messages(
	piMessages: PiAgentMessage[],
	m0: string,
	m1: string,
	mural?: { enabled: boolean; supportsVision: boolean; dataUrl?: string },
	timestampHint?: number,
): number {
	const firstTimestamp = timestampHint ?? piMessages[0]?.timestamp;
	const baseTimestamp =
		typeof firstTimestamp === "number" ? firstTimestamp : Date.now();
	// Pi's native image part is `{ type: "image", data: base64, mimeType }` —
	// serializers rebuild `data:…;base64,…` for providers. OpenCode uses a
	// file-part with a data URL; same PNG bytes, different envelope.
	const muralImage =
		mural?.enabled && mural.supportsVision && mural.dataUrl
			? piImageFromDataUrl(mural.dataUrl)
			: null;
	const m0Content: (PiTextContent | PiImageContent)[] = [
		{ type: "text", text: m0 },
		...(muralImage ? [muralImage] : []),
	];
	const insertionIndex = placePiInitialSystemAtHead(piMessages);
	piMessages.splice(
		insertionIndex,
		0,
		{
			role: "user",
			content: m0Content,
			timestamp: baseTimestamp - 2,
		},
		{
			role: "user",
			content: [{ type: "text", text: m1 }],
			timestamp: baseTimestamp - 1,
		},
	);
	return insertionIndex;
}

// Cached bytes and their boundary come from one row. Replaying them must not
// depend on live marker validation or fresh rendering succeeding.
function replayCompletePiPrefix(
	db: ContextDatabase,
	state: PiM0M1State,
	row: CachedPiM0M1Row,
	compartments: PiCompartment[],
	messages: PiAgentMessage[],
	entryIds: readonly (string | undefined)[] | undefined,
	reason: string | null,
): PiM0M1InjectionResult {
	let m0 = decodeCachedM0(row.cached_m0_bytes) ?? "";
	const m1 = decodeCachedM1(row, state.sessionId);
	rememberPiMuralPayload(
		state.sessionId,
		row.cached_m0_mural_data_url,
		row.cached_m0_mural_hash,
	);
	const mural = m0.includes("<memory-mural>")
		? muralForWire(state.sessionId)
		: undefined;
	if (!mural) m0 = stripMemoryMuralBlock(m0);
	const trimBoundaryId = row.cached_m0_last_baseline_end_message_id;
	const skippedVisibleMessages = trimBoundaryId
		? trimPiMessagesToBoundary(
				messages,
				entryIds,
				trimBoundaryId,
				false,
				state.sessionId,
				row.cached_trim_partial === 1,
				(ids) =>
					queueAutoSearchHintDecisionRetirement(db, state.sessionId, ids),
			)
		: 0;
	const head: PiAgentMessage[] = [];
	prependM0M1Messages(head, m0, m1, mural, messages[0]?.timestamp);
	const insertionIndex = placePiInitialSystemAtHead(messages);
	messages.splice(insertionIndex, 0, ...structuredClone(head));
	const result: PiM0M1InjectionResult = {
		injected: true,
		compartmentCount: compartments.length,
		factCount: 0,
		memoryCount: parseMemoryBlockIds(row.memory_block_ids).length,
		skippedVisibleMessages,
		m0Materialized: false,
		m0Reason: reason,
		m0Bytes: m0.length,
		m1Bytes: m1.length,
		contentionExhausted: true,
		renderedBoundary: resolveRenderedCompartmentBoundary(
			compartments,
			trimBoundaryId,
		),
		m1RenderedCoverage: null,
		syntheticLeadingCount: insertionIndex + 2,
	};
	if (state.freezePrefixForPass)
		state.preparedPrefix = {
			result,
			messages: head,
			trimBoundaryId,
			trimBoundaryPartial: row.cached_trim_partial === 1,
		};
	return result;
}

export function prepareCachedM0M1PiReplay(
	state: PiM0M1State,
	db: ContextDatabase,
	rowOverride?: CachedPiM0M1Row | null,
): PiM0M1State["preparedPrefix"] {
	const cached =
		rowOverride === undefined
			? readCachedPiM0M1Row(db, state.sessionId)
			: rowOverride;
	if (!cached?.cached_m0_bytes || !cached.cached_m1_bytes) return undefined;
	const snapshot: PiM0M1State = {
		...state,
		freezePrefixForPass: true,
		preparedPrefix: undefined,
	};
	replayCompletePiPrefix(db, snapshot, cached, [], [], undefined, "cache_hit");
	return snapshot.preparedPrefix;
}

export function injectM0M1Pi(
	state: PiM0M1State,
	db: ContextDatabase,
	piMessages: PiAgentMessage[],
	entryIds?: readonly (string | undefined)[],
	recomputeM1ThisPass = false,
	passSnapshot?: PiM0M1PassSnapshot,
): PiM0M1InjectionResult {
	if (state.preparedPrefix) {
		const prepared = state.preparedPrefix;
		const skippedVisibleMessages = prepared.trimBoundaryId
			? trimPiMessagesToBoundary(
					piMessages,
					entryIds,
					prepared.trimBoundaryId,
					false,
					state.sessionId,
					prepared.trimBoundaryPartial,
					(ids) =>
						queueAutoSearchHintDecisionRetirement(db, state.sessionId, ids),
				)
			: 0;
		const head = structuredClone(prepared.messages);
		// Timestamps are Pi envelope metadata, not cached provider content. Keep
		// their existing position relative to the first retained raw message.
		const timestamp = piMessages[0]?.timestamp;
		if (typeof timestamp === "number") {
			head[0].timestamp = timestamp - 2;
			head[1].timestamp = timestamp - 1;
		}
		const insertionIndex = placePiInitialSystemAtHead(piMessages);
		piMessages.splice(insertionIndex, 0, ...head);
		return {
			...prepared.result,
			skippedVisibleMessages,
			syntheticLeadingCount: insertionIndex + 2,
		};
	}
	// One snapshot for the WHOLE decision: the materialize decision and every
	// cache replay normalize against this same publish sequence. The snapshot is
	// refreshed only when the lock-time CAS proves that a publisher advanced it.
	const snapshot =
		passSnapshot ??
		createPiM0M1PassSnapshot({
			db,
			sessionId: state.sessionId,
			compactionOff: state.compactionOff === true,
		});
	const currentCompartments = snapshot.compartments;
	let decision = mustMaterializePi(state, db, currentCompartments, snapshot);
	if (decision.value) {
		const mismatch = decision.mismatch
			? ` mismatch=${JSON.stringify(decision.mismatch)}`
			: "";
		logSession(
			state.sessionId,
			`pi m[0] HARD fold firing: reason=${decision.reason ?? "unknown"}${mismatch}`,
		);
	}
	let m0 = "";
	let m1 = PI_M1_PLACEHOLDER;
	let markers: PiM0SnapshotMarkers | null = null;
	let materialized = false;
	let contentionExhausted = false;
	// Tokens of a freshly rendered m[1] without its <memory-updates> block; null
	// when this pass replays stored bytes.
	let m1PressureTokens: number | null = null;
	let m1Recomputed = false;
	let wrapupPublicationUnconfirmed: boolean | undefined;
	let freshFallbackRenderedMemoryIds: number[] | null = null;

	if (decision.value) {
		// On contention exhaustion, reuse the cached m[0]/m[1] pair rather than
		// throwing (matches OpenCode injectM0M1). A sibling process mutated state
		// mid-materialization; serving the slightly-stale cached pair this pass is
		// correct and the next pass retries — dropping injection entirely would lose
		// the whole history block.
		try {
			const result = materializeM0PiWithRetry(state, db, 3, snapshot);
			m0 = result.m0;
			m1 = result.m1;
			markers = result.snapshotMarkers;
			materialized = true;
			m1Recomputed = true;
		} catch (error) {
			if (!(error instanceof PiMaterializeContentionError)) throw error;

			// Replay the pair captured when this pass began. A sibling may publish a
			// newer pair while materialization retries, but adopting it here would make
			// this request's prefix change without an authorized bust.
			const cached = state.allowFreshContentionFallback
				? null
				: snapshot.cachedRow;
			if (cached?.cached_m0_bytes && cached.cached_m1_bytes) {
				return replayCompletePiPrefix(
					db,
					state,
					cached,
					currentCompartments,
					piMessages,
					entryIds,
					decision.reason,
				);
			}
			const fresh = renderFreshM0PiNonPersisted(state, db);
			m0 = fresh.m0;
			markers = fresh.snapshotMarkers;
			freshFallbackRenderedMemoryIds = fresh.renderedMemoryIds;
			contentionExhausted = true;
		}
	} else {
		const meta = snapshot.sessionMeta;
		m0 = decodeCachedM0(meta.cachedM0Bytes) ?? "";
		rememberPiMuralPayload(
			state.sessionId,
			meta.cachedM0MuralDataUrl,
			meta.cachedM0MuralHash,
		);
		markers = getCachedMarkers(
			db,
			state,
			currentCompartments,
			meta,
			snapshot.cachedRow,
		);
		if (!m0 || !markers) {
			decision = { value: true, reason: "cache_invalid" };
			try {
				const result = materializeM0PiWithRetry(state, db, 3, snapshot);
				m0 = result.m0;
				m1 = result.m1;
				markers = result.snapshotMarkers;
				materialized = true;
				m1Recomputed = true;
			} catch (error) {
				if (!(error instanceof PiMaterializeContentionError)) throw error;
				const cached = state.allowFreshContentionFallback
					? null
					: snapshot.cachedRow;
				if (cached?.cached_m0_bytes && cached.cached_m1_bytes) {
					return replayCompletePiPrefix(
						db,
						state,
						cached,
						currentCompartments,
						piMessages,
						entryIds,
						decision.reason,
					);
				}
				// Cache was already invalid (no usable cached m[0]/markers to reuse) AND
				// we lost the materialize lock to a sibling process. Dropping injection
				// would lose the whole history block, so render a fresh non-persisted
				// m[0]/m[1] as a last resort — the next pass re-materializes and persists.
				const fresh = renderFreshM0PiNonPersisted(state, db);
				m0 = fresh.m0;
				markers = fresh.snapshotMarkers;
				freshFallbackRenderedMemoryIds = fresh.renderedMemoryIds;
				contentionExhausted = true;
				logSession(
					state.sessionId,
					"pi m[0] cache_invalid materialization contention exhausted; rendered fresh non-persisted m[0]/m[1]",
				);
			}
		}
	}

	if (!markers) {
		throw new PiMaterializeContentionError(
			`missing m[0] markers for ${state.sessionId}`,
		);
	}
	if (materialized) {
		// m[1] was rendered and persisted atomically inside materializeM0Pi.
	} else if (contentionExhausted && freshFallbackRenderedMemoryIds) {
		const freshM1 = renderM1PiWithMetadata(
			state,
			db,
			markers,
			freshFallbackRenderedMemoryIds,
		);
		m1 = freshM1.text;
		m1PressureTokens = freshM1.pressureTokens;
		m1Recomputed = true;
	} else if (contentionExhausted) {
		// m[1] was replayed with the cached m[0] pair above.
	} else if (recomputeM1ThisPass) {
		try {
			const refreshed = softRefreshCachedM1Pi({
				state,
				db,
				m0Bytes: Buffer.from(m0, "utf8"),
				markers,
				compartmentsForNormalization: currentCompartments,
			});
			m0 = refreshed.m0;
			m1 = refreshed.m1;
			markers = refreshed.markers;
			m1PressureTokens = refreshed.pressureTokens;
			m1Recomputed = refreshed.recomputed;
			wrapupPublicationUnconfirmed = refreshed.wrapupPublicationUnconfirmed;
		} catch (error) {
			if (!state.allowFreshContentionFallback) throw error;
			// Force recovery cannot depend on winning the soft-refresh write lock.
			const fresh = renderFreshM0PiNonPersisted(state, db);
			m0 = fresh.m0;
			markers = fresh.snapshotMarkers;
			freshFallbackRenderedMemoryIds = fresh.renderedMemoryIds;
			const delta = renderM1PiWithMetadata(
				state,
				db,
				markers,
				fresh.renderedMemoryIds,
			);
			m1 = delta.text;
			m1PressureTokens = delta.pressureTokens;
			m1Recomputed = true;
			contentionExhausted = true;
		}
	} else {
		const replayed = replayCachedM1Pi(
			db,
			state,
			currentCompartments,
			snapshot.cachedRow,
		);
		m0 = replayed.m0;
		m1 = replayed.m1;
		markers = replayed.markers;
	}

	// Pressure backstop refold (parity with OpenCode) — only on Pi's cache-busting
	// recompute gate (`executedWorkThisPass`) where m[1] was freshly recomputed;
	// defer passes replay persisted bytes and must never live-read/refold. Two
	// independent triggers (either one folds), both measured on the m[1] surface
	// WITHOUT its <memory-updates> block:
	//   1. m[1]/m[0] SIZE RATIO — gated by M0_DRIFT_RATIO_FLOOR so a tiny early
	//      m[0] doesn't make 15% trivially exceeded and refold every pass.
	//   2. m[1] ABSOLUTE CAP — when m[0] is small the ratio test is suppressed, so
	//      m[1] could otherwise grow unbounded after the new_compartment trigger
	//      was removed. Fold once m[1] exceeds a fixed share of the history budget.
	// Memory corrections (agent fragments and stale-memory markers) render inside
	// their own allowance and are never the reason for a fold: a fold re-reads
	// current memory rows and would publish automated edits early. The old
	// "more than 40 corrections" trigger is gone for the same reason.
	// Token counts (NOT char lengths) on both sides of the ratio — parity with
	// OpenCode. The documented intent is "m[1] exceeds ~15% of m[0] tokens";
	// char length diverges from token count on XML-heavy / non-Latin content.
	const M0_DRIFT_RATIO_FLOOR_TOKENS = 500;
	const M1_DRIFT_RATIO = 0.15;
	const M1_ABSOLUTE_CAP_RATIO = 0.2;
	const m1AbsoluteBudget =
		(state.historyBudgetTokens ?? DEFAULT_HISTORY_BUDGET_TOKENS) *
		M1_ABSOLUTE_CAP_RATIO;
	const counted = cachedInjectionTokenCounts(state.sessionId, m0, m1);
	const m0Tokens = counted.m0Tokens;
	const m1Tokens =
		m1PressureTokens ?? (m1 === PI_M1_PLACEHOLDER ? 0 : counted.m1Tokens);
	const m1HasContent = m1Tokens > 0;
	const m1OverAbsoluteCap = m1HasContent && m1Tokens > m1AbsoluteBudget;
	if (
		!materialized &&
		!contentionExhausted &&
		m1Recomputed &&
		recomputeM1ThisPass &&
		!state.skipPressureRefold &&
		(m1OverAbsoluteCap ||
			(m1HasContent &&
				m0Tokens >= M0_DRIFT_RATIO_FLOOR_TOKENS &&
				m1Tokens > m0Tokens * M1_DRIFT_RATIO))
	) {
		decision = { value: true, reason: "drift" };
		try {
			const result = materializeM0PiWithRetry(state, db, 3, snapshot);
			m0 = result.m0;
			m1 = result.m1;
			markers = result.snapshotMarkers;
			materialized = true;
		} catch (error) {
			if (!(error instanceof PiMaterializeContentionError)) throw error;
			// Keep the un-refolded m[0]/m[1]; next pass retries the fold.
		}
	}

	const boundaryId = findCompartmentBoundaryForSnapshot(markers);
	const renderedBoundary = resolveRenderedCompartmentBoundary(
		currentCompartments,
		boundaryId,
	);
	// lastBaselineEndMessageId can come from either m[0] or m[1]. Since the first
	// compartment may be in m[1] while m[0] is still empty, use the latest baseline
	// end message id for trimming instead of the m[0] coverage boundary.
	const trimBoundaryId = markers.lastBaselineEndMessageId;
	// m[1]-side coverage watermark for the deferred-marker drain (liveness
	// fix): fresh publications render their compartment into the m[1] delta —
	// m[0] folds new compartments only on a HARD bust — so the m[0] snapshot
	// boundary above stays behind the pending marker until an unrelated HARD
	// fold. The drain may apply once the marker is covered by a compartment
	// THIS pass actually rendered into m[1]. Derived from the SAME compartment
	// snapshot the m[1] render used (TOCTOU: the drain gate must never
	// re-derive this from live DB rows), and only when m[1] was freshly
	// recomputed this pass without a contention fallback — the sibling-
	// fallback (stale bytes, recomputed=false) and pure-replay branches leave
	// it null so the drain preserves the deferred signal. Compartments at or
	// below markers.maxCompartmentSeq are m[0] content already certified by
	// renderedBoundary; only compartments beyond that watermark are m[1]
	// content, so the latest snapshot compartment qualifies exactly when the
	// m[1] delta carried it.
	let m1RenderedCoverage: PiRenderedCompartmentBoundary | null = null;
	if (m1Recomputed && !contentionExhausted) {
		const latestM1Compartment = currentCompartments.at(-1);
		if (
			latestM1Compartment &&
			latestM1Compartment.sequence > markers.maxCompartmentSeq &&
			latestM1Compartment.endMessageId.length > 0 &&
			latestM1Compartment.endBlockIndex == null
		) {
			m1RenderedCoverage = {
				endMessageId: latestM1Compartment.endMessageId,
				ordinal:
					typeof latestM1Compartment.endMessage === "number"
						? latestM1Compartment.endMessage
						: null,
			};
		}
	}
	const trimBoundaryPartial = markers.lastBaselineEndPartial;
	const skippedVisibleMessages = trimBoundaryId
		? trimPiMessagesToBoundary(
				piMessages,
				entryIds,
				trimBoundaryId,
				false,
				state.sessionId,
				trimBoundaryPartial,
				(ids) =>
					queueAutoSearchHintDecisionRetirement(db, state.sessionId, ids),
			)
		: 0;
	const muralWire = m0.includes("<memory-mural>")
		? muralForWire(state.sessionId)
		: undefined;
	// A legacy row with no paired payload cannot replay its old image part. Since
	// that omission already changes provider-visible bytes, remove the false text
	// claiming an image follows and keep the fallback internally consistent.
	if (!muralWire) m0 = stripMemoryMuralBlock(m0);
	const insertionIndex = prependM0M1Messages(piMessages, m0, m1, muralWire);
	logSession(
		state.sessionId,
		`injected m[0]/m[1] into Pi messages (${m0.length} + ${m1.length} bytes, materialized=${materialized}${decision.reason ? ` reason=${decision.reason}` : ""})`,
	);
	const comparison = decision.mismatch;
	const systemHashPrev =
		comparison?.signal === "systemHash" && typeof comparison.cached === "string"
			? comparison.cached
			: null;
	const systemHashNew =
		comparison?.signal === "systemHash" &&
		typeof comparison.current === "string"
			? comparison.current
			: null;
	const m0ModelKeyPrev =
		comparison?.signal === "modelKey" && typeof comparison.cached === "string"
			? comparison.cached
			: null;
	const m0ModelKeyNew =
		comparison?.signal === "modelKey" && typeof comparison.current === "string"
			? comparison.current
			: null;
	// The memories this session's served pair shows, from its visible manifest.
	// Counting live rows here would load memory rows on every pass, including
	// SOFT and defer passes that must not read them.
	const memoryCount = parseMemoryBlockIds(
		(
			{
				memory_block_ids: readSessionMetaCollection(
					db,
					state.sessionId,
					"memory_block_ids",
				),
			} as { memory_block_ids: string | null } | null
		)?.memory_block_ids ?? null,
	).length;
	const result: PiM0M1InjectionResult = {
		injected: true,
		compartmentCount: currentCompartments.length,
		factCount: 0, // v2: facts retired as a render source (facts = promoted memories)
		memoryCount,
		skippedVisibleMessages,
		m0Materialized: materialized,
		m0Reason: decision.reason,
		systemHashPrev: materialized ? systemHashPrev : null,
		systemHashNew: materialized ? systemHashNew : null,
		m0ModelKeyPrev: materialized ? m0ModelKeyPrev : null,
		m0ModelKeyNew: materialized ? m0ModelKeyNew : null,
		m0Bytes: m0.length,
		m1Bytes: m1.length,
		contentionExhausted,
		wrapupPublicationUnconfirmed,
		renderedBoundary,
		m1RenderedCoverage,
		// Skip entries before the retained message tail and Magic Context's two
		// synthetic history messages.
		syntheticLeadingCount: insertionIndex + 2,
	};
	if (state.freezePrefixForPass)
		state.preparedPrefix = {
			result,
			messages: structuredClone(
				piMessages.slice(insertionIndex, insertionIndex + 2),
			),
			trimBoundaryId,
			trimBoundaryPartial,
		};
	return result;
}

export function clearM0M1PiCache(
	db: ContextDatabase,
	sessionId: string,
	reason: string,
): void {
	clearCachedM0M1(db, sessionId);
	setCachedBoundary(db, sessionId, null);
	cachedMuralBySession.delete(sessionId);
	logSession(sessionId, `cleared cached m[0] (${reason})`);
}

export interface PiInjectionResult {
	injected: boolean;
	compartmentCount: number;
	factCount: number;
	memoryCount: number;
	skippedVisibleMessages: number;
	/** Exact system-hash operands when that comparison caused materialization. */
	systemHashPrev?: string | null;
	systemHashNew?: string | null;
	/** Exact canonical model-key operands when that comparison caused materialization. */
	m0ModelKeyPrev?: string | null;
	m0ModelKeyNew?: string | null;
}

let prefixWriteSequence = 0;

/** A savepoint must not commit cached head messages separately from the caller's thinking removals. */
function beginPrefixWrite(
	db: ContextDatabase,
	nested: boolean,
): {
	commit(): void;
	rollback(): void;
} {
	const name = `pi_prefix_${++prefixWriteSequence}`;
	if (nested) db.exec(`SAVEPOINT ${name}`);
	return {
		commit() {
			db.exec(nested ? `RELEASE SAVEPOINT ${name}` : "COMMIT");
		},
		rollback() {
			db.exec(nested ? `ROLLBACK TO SAVEPOINT ${name}` : "ROLLBACK");
			if (nested) db.exec(`RELEASE SAVEPOINT ${name}`);
		},
	};
}
