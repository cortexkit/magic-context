/**
 * Pi pressure computation — OpenCode-equivalent semantics.
 *
 * Pi's built-in `ctx.getContextUsage()` reports a `percent` field
 * computed as `(input + output + cacheRead + cacheWrite) / contextWindow`.
 * That includes output tokens, which makes Pi's percentage drift above
 * the wire-input-only pressure OpenCode tracks. The drift is small but
 * material:
 *
 *   - Test assertions expect exact integer percentages (40, 50, …) and
 *     Pi off-by-output produces 40.1, 46.9, … on the same inputs.
 *   - The overflow-recovery path's "use detectedContextLimit for next
 *     pressure pass" contract is unimplementable if Pi keeps reporting
 *     its own percent — that field is locked to Pi's `contextWindow`
 *     from settings/models.json and cannot be re-divided by the
 *     post-overflow limit.
 *
 * The fix is to compute pressure ourselves from the latest assistant
 * message's `usage` field, exactly the way OpenCode's
 * `event-handler.ts` does:
 *
 *     inputTokens = min(input + cacheRead + cacheWrite, totalTokens - output)
 *     percentage  = (inputTokens / contextLimit) * 100
 *
 * The contextLimit MUST already be the output-reserved safe window, with any
 * persisted `session_meta.detected_context_limit` applied to the raw window
 * first. Callers resolve that ordering before invoking this helper, mirroring
 * OpenCode's `resolveContextLimit()` path.
 */

import type { SessionMeta } from "@magic-context/core/features/magic-context/types";
import { sessionLog } from "@magic-context/core/shared/logger";
import type { Database } from "@magic-context/core/shared/sqlite";
import {
	hasTrustedAbsoluteWall,
	MIN_PLAUSIBLE_CONTEXT_LIMIT,
	type WindowGeometryResult,
} from "@magic-context/core/shared/window-geometry";

// OpenCode's model resolver uses the same 3M sanity ceiling. Without an
// authoritative window, a larger billing counter is not proof of capacity.
// Catalog windows remain advisory so accepted measurements can repair them.
export const MAX_UNKNOWN_PI_INPUT_TOKENS = 3_000_000;

export function piPressureEvidenceLimit(
	geometry?: WindowGeometryResult,
): number {
	return geometry && hasTrustedAbsoluteWall(geometry)
		? geometry.derivation.absoluteWall
		: MAX_UNKNOWN_PI_INPUT_TOKENS;
}

const rejectedUsageLogged = new Set<string>();
const rejectedProviderUsage = new Set<string>();

export function recordPiProviderUsageValidity(
	sessionId: string,
	rejected: boolean,
): void {
	if (rejected) rejectedProviderUsage.add(sessionId);
	else rejectedProviderUsage.delete(sessionId);
}

export function piProviderUsageWasRejected(sessionId: string): boolean {
	return rejectedProviderUsage.has(sessionId);
}

export function noteRejectedPiUsage(
	sessionId: string,
	reading: number,
	limit: number,
	source: string,
): void {
	if (rejectedUsageLogged.has(sessionId)) return;
	rejectedUsageLogged.add(sessionId);
	sessionLog(
		sessionId,
		`provider_usage_not_single_request: ${source} input ${reading} exceeds pressure evidence bound ${limit}; ignoring possible turn-aggregate billing usage and using request estimates`,
	);
}

export interface PiAssistantUsage {
	input?: number;
	output?: number;
	cacheRead?: number;
	cacheWrite?: number;
	totalTokens?: number;
	/**
	 * Oh My Pi's provider-reported context occupancy (`Usage.contextTokens`):
	 * the size of the conversation after the reply, including the reply's own
	 * output. It is used only when the counters above give no reading (see
	 * piUsageInputTokens).
	 */
	contextTokens?: number;
	/**
	 * `contextTokens` once more, when the provider's server counted it and the
	 * counters above may add up several requests. See serverConversationTokens.
	 */
	conversationTokens?: number;
}

export interface PiPressure {
	/** Tokens charged against contextLimit, mirroring OpenCode's pressure-input definition. */
	inputTokens: number;
	/** Percentage of contextLimit. Capped at 0 when contextLimit is unknown. */
	percentage: number;
}

/**
 * Extract `usage` from a Pi `event.message` assistant payload.
 * Pi puts the usage in `message.usage` per its AssistantMessage type.
 * Returns null when the message is not an assistant or carries no
 * usage data (aborted/error messages have no usage).
 */
export function extractAssistantUsage(
	message: unknown,
): PiAssistantUsage | null {
	if (!message || typeof message !== "object") return null;
	const m = message as { role?: unknown; usage?: unknown };
	if (m.role !== "assistant") return null;
	if (!m.usage || typeof m.usage !== "object") return null;
	const u = m.usage as Record<string, unknown>;
	const result: PiAssistantUsage = {};
	if (typeof u.input === "number") result.input = u.input;
	if (typeof u.output === "number") result.output = u.output;
	if (typeof u.cacheRead === "number") result.cacheRead = u.cacheRead;
	if (typeof u.cacheWrite === "number") result.cacheWrite = u.cacheWrite;
	if (typeof u.totalTokens === "number") result.totalTokens = u.totalTokens;
	if (typeof u.contextTokens === "number")
		result.contextTokens = u.contextTokens;
	const conversationTokens = serverConversationTokens(message);
	if (conversationTokens !== undefined)
		result.conversationTokens = conversationTokens;
	return result;
}

/**
 * The size of the whole conversation as the provider's server counted it, for
 * a reply from a provider that runs a whole tool loop itself and adds the
 * tokens of all its requests up. Undefined for every other reply.
 *
 * `contextTokens` alone doesn't say where it comes from. Oh My Pi's Kiro
 * provider derives it from a percentage and the configured window, which can
 * be wrong, and it reports one request. So it counts only when a provider
 * extension names the server as its source, or for Antigravity's protocol,
 * whose built-in provider in Oh My Pi passes the server's number on.
 */
function serverConversationTokens(message: unknown): number | undefined {
	const { api, usage } = message as {
		api?: unknown;
		usage: { contextTokens?: unknown; contextTokensSource?: unknown };
	};
	const source =
		usage.contextTokensSource ??
		(api === "antigravity-acp" ? "server" : undefined);
	const tokens = usage.contextTokens;
	return source === "server" &&
		typeof tokens === "number" &&
		Number.isSafeInteger(tokens) &&
		tokens > 0
		? tokens
		: undefined;
}

/**
 * Compute OpenCode-equivalent pressure from a Pi usage payload + the
 * effective context limit. Returns null when no usage is available.
 *
 * The formula intentionally omits output tokens — they're not part of
 * the prefix sent to the next prompt, so they don't count against
 * cacheable-prefix pressure. This matches
 * `packages/plugin/src/hooks/magic-context/event-handler.ts:388-397`
 * exactly:
 *
 *     totalInputTokens = info.tokens.input + info.tokens.cache.read + info.tokens.cache.write
 *
 * OpenAI reports cached input as a subset of input tokens. Pi versions before
 * its cached-input normalization exposed both the inclusive input value and
 * cacheRead. `totalTokens - output` is therefore a second prompt-only reading:
 * taking the smaller value handles either representation without adding output.
 */
export function computePiPressure(
	usage: PiAssistantUsage | null,
	contextLimit: number,
	absoluteWall?: number,
): PiPressure | null {
	const inputTokens = piUsageInputTokens(usage);
	if (
		inputTokens === null ||
		inputTokens > (absoluteWall ?? MAX_UNKNOWN_PI_INPUT_TOKENS)
	)
		return null;
	const percentage = contextLimit > 0 ? (inputTokens / contextLimit) * 100 : 0;
	return { inputTokens, percentage };
}

/**
 * The prompt size of one reply: input plus cache read plus cache write. When
 * `totalTokens` minus `output` is smaller, that is used instead, because some
 * providers count cached tokens inside `input` as well and the plain sum would
 * count them twice.
 *
 * Oh My Pi's `contextTokens` stands in only when the prompt counters read
 * nothing: its Antigravity CLI provider reports each tool-call step with that
 * field alone. Where the counters are also present (Cursor, Google generations
 * split into segments, an Antigravity CLI turn end) the value is the whole
 * conversation including the reply's output, and Cursor has reported it above
 * the model's window, so it never replaces them as it is.
 *
 * As `conversationTokens`, it bounds the counters: no single request is larger
 * than the whole conversation, while the sum of a turn's requests can be many
 * times larger.
 */
export function piUsageInputTokens(
	usage: PiAssistantUsage | null,
): number | null {
	if (!usage) return null;
	const input = usage.input ?? 0;
	const cacheRead = usage.cacheRead ?? 0;
	const cacheWrite = usage.cacheWrite ?? 0;
	const componentPromptTokens = input + cacheRead + cacheWrite;
	const totalPromptTokens =
		typeof usage.totalTokens === "number" &&
		Number.isFinite(usage.totalTokens) &&
		typeof usage.output === "number" &&
		Number.isFinite(usage.output)
			? Math.max(0, usage.totalTokens - usage.output)
			: undefined;
	const inputTokens =
		totalPromptTokens !== undefined && totalPromptTokens > 0
			? Math.min(componentPromptTokens, totalPromptTokens)
			: componentPromptTokens;
	if (inputTokens > 0 && Number.isFinite(inputTokens))
		return Math.min(inputTokens, usage.conversationTokens ?? inputTokens);
	return positiveContextTokens(usage.contextTokens);
}

/** Oh My Pi's `contextTokens` when it is a finite count above zero. */
function positiveContextTokens(value: unknown): number | null {
	return typeof value === "number" && Number.isFinite(value) && value > 0
		? value
		: null;
}

export interface PiPressureSnapshot extends PiPressure {
	/** Usable prompt-token denominator used for both percentage and display. */
	contextLimit?: number;
}

export interface ResolvePiPressureSnapshotArgs {
	persistedPercentage: number;
	persistedInputTokens: number;
	liveInputTokens?: number | null;
	usableContextLimit?: number;
	/** Scheduler recovery latch, used for historian admission, never a display denominator. */
	minimumPercentage?: number;
}

/**
 * Resolve one pressure pair for every Pi scheduler and display consumer.
 *
 * Pi's live estimate protects long, tool-heavy turns between assistant usage rows,
 * while the persisted input count is the provider-reported prompt-token source.
 * Whichever numerator is larger is divided by the actual usable window exactly
 * once. A separate safety-scaled denominator would make the percentage disagree
 * with the token/limit pair shown to users.
 */
export function resolvePiPressureSnapshot(
	args: ResolvePiPressureSnapshotArgs,
): PiPressureSnapshot {
	const persistedInputTokens =
		Number.isFinite(args.persistedInputTokens) && args.persistedInputTokens > 0
			? args.persistedInputTokens
			: 0;
	const liveInputTokens =
		typeof args.liveInputTokens === "number" &&
		Number.isFinite(args.liveInputTokens) &&
		args.liveInputTokens > 0
			? args.liveInputTokens
			: 0;
	const inputTokens = Math.max(persistedInputTokens, liveInputTokens);
	const contextLimit =
		typeof args.usableContextLimit === "number" &&
		Number.isFinite(args.usableContextLimit) &&
		args.usableContextLimit >= MIN_PLAUSIBLE_CONTEXT_LIMIT
			? args.usableContextLimit
			: undefined;

	if (contextLimit !== undefined) {
		return {
			inputTokens,
			percentage: Math.max(
				inputTokens > 0 ? (inputTokens / contextLimit) * 100 : 0,
				Number.isFinite(args.minimumPercentage)
					? (args.minimumPercentage ?? 0)
					: 0,
			),
			contextLimit,
		};
	}

	const inferredLimit = persistedInputTokens / (args.persistedPercentage / 100);
	const validInferredLimit =
		Number.isFinite(inferredLimit) &&
		inferredLimit >= MIN_PLAUSIBLE_CONTEXT_LIMIT;
	return {
		inputTokens,
		percentage: validInferredLimit ? (inputTokens / inferredLimit) * 100 : 0,
		...(validInferredLimit ? { contextLimit: inferredLimit } : {}),
	};
}

// Sessions whose current run of set-aside estimates has already been logged.
// Cleared when a usable reading arrives, so each run logs exactly once.
const estimateSetAsideLogged = new Set<string>();

/** A usable reading ends the set-aside episode for the session. */
export function notePiUsageReadingUsed(sessionId: string): void {
	estimateSetAsideLogged.delete(sessionId);
}

function entryUsageTokens(usage: unknown): number {
	if (!usage || typeof usage !== "object") return 0;
	const u = usage as Record<string, unknown>;
	const n = (value: unknown) =>
		typeof value === "number" && Number.isFinite(value) ? value : 0;
	return (
		n(u.totalTokens) ||
		n(u.input) + n(u.output) + n(u.cacheRead) + n(u.cacheWrite) ||
		(positiveContextTokens(u.contextTokens) ?? 0)
	);
}

/**
 * Whether Pi's `getContextUsage().tokens` is currently a character-count
 * estimate of the whole raw session branch rather than a figure anchored on
 * recorded provider usage.
 *
 * Pi (0.87, `estimateProjectedContextTokens`) trusts the last assistant usage
 * only while no `context_edit` or `compaction` entry follows it. When one does
 * (Pi appends a `context_edit` to hide a failed attempt before an automatic
 * retry, e.g. after a WebSocket close), it re-estimates every message on the
 * branch at chars/4. Pi's branch is the unreduced session file, so that figure
 * ignores everything Magic Context removed from the served request and says
 * nothing about what the provider actually receives.
 *
 * Mirrors Pi's rule on the raw branch: the newest assistant entry with usable
 * usage (not aborted or errored, non-zero) against the newest invalidating
 * entry. Oh My Pi also anchors on a reply whose only usage is `contextTokens`
 * (its Antigravity CLI tool-call steps), so that counts as usage here too.
 */
export function isPiLiveUsageRawBranchEstimate(
	branchEntries: readonly unknown[] | null | undefined,
): boolean {
	if (!branchEntries) return false;
	for (let index = branchEntries.length - 1; index >= 0; index -= 1) {
		const entry = branchEntries[index] as
			| { type?: unknown; message?: unknown }
			| null
			| undefined;
		if (!entry || typeof entry !== "object") continue;
		if (entry.type === "context_edit" || entry.type === "compaction")
			return true;
		if (entry.type !== "message") continue;
		if (piMessageAnchorsLiveUsage(entry.message)) return false;
	}
	return false;
}

/**
 * Whether a message, once on the branch, is the provider usage Pi anchors its
 * live figure on: an assistant reply that was not aborted or errored and
 * reports non-zero usage.
 */
export function piMessageAnchorsLiveUsage(message: unknown): boolean {
	const m = message as
		| { role?: unknown; stopReason?: unknown; usage?: unknown }
		| null
		| undefined;
	return (
		m?.role === "assistant" &&
		m.stopReason !== "aborted" &&
		m.stopReason !== "error" &&
		entryUsageTokens(m.usage) > 0
	);
}

/**
 * Runs isPiLiveUsageRawBranchEstimate on the branch read from a Pi context's
 * session manager. Returns false when the branch cannot be read, so the live
 * figure is then used as it was before this check existed.
 */
export function isPiContextUsageRawBranchEstimate(
	sessionManager: unknown,
): boolean {
	try {
		const manager = sessionManager as
			| { getBranch?: () => unknown[] }
			| null
			| undefined;
		if (typeof manager?.getBranch !== "function") return false;
		return isPiLiveUsageRawBranchEstimate(manager.getBranch());
	} catch {
		return false;
	}
}

export interface ResolveGuardedPiPressureSnapshotArgs
	extends ResolvePiPressureSnapshotArgs {
	/** Absolute request wall, not the output-reserved percentage denominator. */
	providerInputLimit?: number;
	/** Tokenized outgoing messages plus the current system/tool envelope. */
	fallbackInputTokens?: number;
	/** Pi's live figure is a raw-branch estimate (see isPiLiveUsageRawBranchEstimate). */
	liveIsRawBranchEstimate?: boolean;
	/**
	 * `persistedInputTokens` is itself Pi's live figure (the caller had no
	 * persisted provider reading and fell back to `getContextUsage()`), so
	 * it is set aside together with the live figure.
	 */
	persistedFromLive?: boolean;
	/** The stored numerator came from a live projection, not a provider reply. */
	persistedIsProjection?: boolean;
}

/**
 * `resolvePiPressureSnapshot` with Pi's raw-branch estimate left out at any
 * size, and no logging. The transform (through
 * resolvePiPressureSnapshotWithEstimateGuard) and the status displays both
 * use it, so `/ctx-status` and the footer show the same figure the pressure
 * decision used.
 */
export function resolveGuardedPiPressureSnapshot(
	args: ResolveGuardedPiPressureSnapshotArgs,
): {
	snapshot: PiPressureSnapshot;
	setAsideEstimate: number | undefined;
	includesRecentMessages: boolean;
} {
	const live =
		typeof args.liveInputTokens === "number" &&
		Number.isFinite(args.liveInputTokens)
			? args.liveInputTokens
			: 0;
	const setAside = args.liveIsRawBranchEstimate === true && live > 0;
	const bound = args.providerInputLimit ?? MAX_UNKNOWN_PI_INPUT_TOKENS;
	const rejectedPersisted = args.persistedInputTokens > bound;
	const rejectedLive = live > bound;
	const sanitized = {
		...args,
		persistedInputTokens: rejectedPersisted ? 0 : args.persistedInputTokens,
		persistedPercentage: rejectedPersisted ? 0 : args.persistedPercentage,
		liveInputTokens: rejectedLive ? undefined : args.liveInputTokens,
	};
	const accepted = setAside
		? {
				...sanitized,
				liveInputTokens: undefined,
				...(args.persistedFromLive
					? { persistedInputTokens: 0, persistedPercentage: 0 }
					: {}),
			}
		: sanitized;
	const snapshot = resolvePiPressureSnapshot(accepted);
	// The persisted reading wins a tie. Oh My Pi can persist the projection
	// itself at tool message_end, so the two equal counts are not provider proof.
	const includesRecentMessages =
		snapshot.inputTokens > 0 &&
		(snapshot.inputTokens === accepted.persistedInputTokens
			? args.persistedFromLive === true || args.persistedIsProjection === true
			: snapshot.inputTokens === accepted.liveInputTokens);
	const setAsideEstimate = setAside ? live : undefined;
	if (args.fallbackInputTokens !== undefined) {
		const withFallback = resolvePiPressureSnapshot({
			...args,
			persistedInputTokens: snapshot.inputTokens,
			persistedPercentage: snapshot.percentage,
			liveInputTokens: args.fallbackInputTokens,
		});
		return {
			snapshot: withFallback,
			setAsideEstimate,
			includesRecentMessages:
				includesRecentMessages ||
				withFallback.inputTokens > snapshot.inputTokens,
		};
	}
	return { snapshot, setAsideEstimate, includesRecentMessages };
}

// Per session, whether Pi's live usage figure was a raw-branch estimate the
// last time the transform or message_end classified it.
const lastLiveUsageClassification = new Map<string, boolean>();
type PiStoredReading = Pick<
	SessionMeta,
	| "lastInputTokens"
	| "lastResponseTime"
	| "lastContextPercentage"
	| "lastUsageContextLimit"
>;
const lastPersistedProjection = new Map<
	string,
	{ db: Database; reading: PiStoredReading }
>();

/** Call inside the projection writer's transaction, before another connection can replace the row. */
export function readPiStoredPressure(
	db: Database,
	sessionId: string,
): PiStoredReading | undefined {
	return (
		db
			.prepare<
				[string],
				PiStoredReading
			>(`SELECT last_input_tokens AS lastInputTokens,
		last_response_time AS lastResponseTime, last_context_percentage AS lastContextPercentage,
		last_usage_context_limit AS lastUsageContextLimit FROM session_meta WHERE session_id = ?`)
			.get(sessionId) ?? undefined
	);
}

export function recordPiPersistedProjection(
	db: Database,
	sessionId: string,
	reading: PiStoredReading | undefined,
): void {
	if (
		reading &&
		[
			reading.lastInputTokens,
			reading.lastResponseTime,
			reading.lastContextPercentage,
			reading.lastUsageContextLimit,
		].every((value) => Number.isFinite(value) && value > 0)
	) {
		lastPersistedProjection.set(sessionId, { db, reading });
	} else if (lastPersistedProjection.get(sessionId)?.db === db) {
		lastPersistedProjection.delete(sessionId);
	}
}

export function isPiPersistedProjection(
	db: Database,
	sessionId: string,
	reading: PiStoredReading,
): boolean {
	const marked = lastPersistedProjection.get(sessionId);
	if (marked?.db !== db) return false;
	// An equal count can still be a new reading if its metadata changed.
	// A write that leaves all four fields equal is indistinguishable here.
	const previous = marked.reading;
	return (
		previous.lastInputTokens === reading.lastInputTokens &&
		previous.lastResponseTime === reading.lastResponseTime &&
		previous.lastContextPercentage === reading.lastContextPercentage &&
		previous.lastUsageContextLimit === reading.lastUsageContextLimit
	);
}

/**
 * Record how the transform or message_end classified Pi's live usage figure
 * (see isPiLiveUsageRawBranchEstimate), for the status displays.
 */
export function recordPiLiveUsageClassification(
	sessionId: string,
	isRawBranchEstimate: boolean,
): void {
	lastLiveUsageClassification.set(sessionId, isRawBranchEstimate);
}

export function clearPiLiveUsageClassification(sessionId: string): void {
	lastLiveUsageClassification.delete(sessionId);
	lastPersistedProjection.delete(sessionId);
	rejectedUsageLogged.delete(sessionId);
	rejectedProviderUsage.delete(sessionId);
}

/**
 * Pressure for the status displays (`/ctx-status` and the footer): the
 * persisted provider reading against Pi's live figure, with the raw-branch
 * estimate set aside exactly as the transform sets it aside.
 *
 * The displays reuse the classification the transform and message_end last
 * recorded instead of walking the branch themselves: the footer redraws on
 * every tool result, the status dialog refreshes on a timer, and background
 * work (such as a recomp) redraws the footer from a command context whose
 * session may no longer be readable. Pi appends the `context_edit` before the
 * retried request's context pass, and the next provider reply runs
 * message_end, so the recorded value follows the branch.
 */
export function resolvePiStatusPressureSnapshot(
	args: ResolveGuardedPiPressureSnapshotArgs & { sessionId: string },
): PiPressureSnapshot {
	const { sessionId, ...pressureArgs } = args;
	return resolveGuardedPiPressureSnapshot({
		...pressureArgs,
		liveIsRawBranchEstimate:
			lastLiveUsageClassification.get(sessionId) === true,
	}).snapshot;
}

/** Log a set-aside raw-branch estimate once per episode for the session. */
export function noteRawBranchEstimateSetAside(
	sessionId: string,
	reading: number,
	source: string,
): void {
	if (estimateSetAsideLogged.has(sessionId)) return;
	estimateSetAsideLogged.add(sessionId);
	sessionLog(
		sessionId,
		`usage reading ${reading} set aside (${source}): Pi re-estimated its whole unreduced session branch because a context edit or compaction follows the last recorded usage (for example after a retried request); keeping the previous reading until provider usage arrives`,
	);
}

/**
 * `resolvePiPressureSnapshot` for the pressure decision, with Pi's raw-branch
 * estimate (see isPiLiveUsageRawBranchEstimate) left out at any size: it is
 * Pi's own figure, not a provider report, and it ignores everything Magic
 * Context removed from the served request. The previous provider reading
 * stands instead, and the first set-aside figure of an episode is logged.
 *
 * A provider reading beyond an authoritative request wall cannot measure one
 * request. Leave it out rather than clamping it into a phantom emergency.
 * Catalog metadata is advisory; accepted measurements can still repair it.
 */
export function resolvePiPressureSnapshotWithEstimateGuard(
	args: ResolveGuardedPiPressureSnapshotArgs & {
		sessionId: string;
		source: string;
	},
): PiPressureSnapshot & { includesRecentMessages: boolean } {
	const { snapshot, setAsideEstimate, includesRecentMessages } =
		resolveGuardedPiPressureSnapshot(args);
	const bound = args.providerInputLimit ?? MAX_UNKNOWN_PI_INPUT_TOKENS;
	const rejected = Math.max(
		args.persistedInputTokens,
		args.liveInputTokens ?? 0,
	);
	if (rejected > bound)
		noteRejectedPiUsage(args.sessionId, rejected, bound, args.source);
	if (setAsideEstimate !== undefined) {
		noteRawBranchEstimateSetAside(
			args.sessionId,
			setAsideEstimate,
			args.source,
		);
	} else if (snapshot.inputTokens > 0) {
		notePiUsageReadingUsed(args.sessionId);
	}
	return { ...snapshot, includesRecentMessages };
}

export function formatPiPressureForLog(snapshot: PiPressureSnapshot): string {
	return `usage=${snapshot.percentage.toFixed(1)}% (${snapshot.inputTokens} tokens, limit=${snapshot.contextLimit ?? "?"})`;
}
