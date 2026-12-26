import type {
	ContextEvent,
	ExtensionAPI,
	ExtensionContext,
} from "@earendil-works/pi-coding-agent";
import { findPiTagIdentityConflict } from "@magic-context/core/features/magic-context/storage-tags";
import {
	exactReusablePrefix,
	type LkgContentField,
	type LkgInputSnapshot,
	lkgContentFields,
} from "@magic-context/core/hooks/magic-context/lkg-slot";
import {
	beginServedRequest,
	commitServedRequest,
	countServedRefusal,
} from "@magic-context/core/hooks/magic-context/served-check";
import { log } from "@magic-context/core/shared/logger";
import {
	withSqliteTransformPass,
	withSqliteTurnDeadline,
} from "@magic-context/core/shared/sqlite";
import {
	type PiNativeDropExpectation,
	piNativeDropWireDifference,
} from "./native-replay-pi";
import { isOmpDumpContext } from "./omp-diagnostic-context";
import {
	isOmpAdvisorRequest,
	isOmpSideContext,
	isOmpStepSummaryRequest,
	isOmpUnmanagedCaptureRequest,
	piWithoutOmpJuice,
} from "./omp-request-kind";
import {
	PI_CONTEXT_BUDGET,
	PI_LATE_LKG_RECOVERY,
	PiContextBudget,
	PiContextDeadlineError,
	PiContextSupersededError,
} from "./pi-context-budget";
import { piCompareDispatch } from "./pi-dispatch-acceptance";
import {
	PI_CHAIN_NO_COMPLETED_RESPONSE,
	type PiChainState,
	type PiPreparedHistory,
	piChainCapableApi,
	piChainedRequest,
	piChainResponse,
	piExpandChainedRequest,
	piPreparedHistory,
	piRestoreCodexFullInput,
} from "./pi-dispatch-chain";
import {
	piCursorConversation,
	piCursorManagedRoots,
} from "./pi-dispatch-cursor";
import { logPiDispatchMismatch } from "./pi-dispatch-diagnostic";
import {
	createPiForeignSessionIndex,
	type PiForeignEvidence,
	type PiForeignSessionIndex,
	piForeignEvidence,
	piProtectPreparedRows,
} from "./pi-dispatch-foreign";
import {
	PI_OMP_GLYPH_NOTICE,
	piEncodeGlyphText,
	piGlyphEncodedMessages,
	piOmpEncodesGlyphs,
	piWithGlyphNotice,
} from "./pi-dispatch-glyph";
import { piDispatchHarm } from "./pi-dispatch-harm";
import {
	type PiHarmPreparedRow,
	piHarmSnapshot,
} from "./pi-dispatch-harm-text";
import { piDispatchShape, piManagedSignature } from "./pi-dispatch-identity";
import { piRefusedPayload } from "./pi-dispatch-refused";
import {
	type PiPreparedStructure,
	preparePiDispatch,
} from "./pi-dispatch-structure";
import { piWithoutMarkupSpaces } from "./pi-dispatch-zero-width";
import {
	ompVersionBefore,
	resolveOmpHostVersion,
	resolvePiHarnessKind,
} from "./pi-harness-kind";
import { PiDegradedPassError } from "./pi-raw-fallback";
import { legacyTui } from "./pi-tui-compat";

const ENTRY_TYPE = "magic-context-turn-refused";
const RETRY_MESSAGE =
	"Magic Context could not safely prepare this turn; send your message again.";
/** Why OMP's auto-learn capture request is refused; it writes no entry. */
export const PI_OMP_CAPTURE_REFUSAL =
	"Magic Context does not send OMP's auto-learn capture: it carries the raw, unmanaged conversation.";
const MAX_UNSENDABLE_NONCES_PER_SESSION = 32;
const MAX_SENT_DIFFERENCES_PER_SESSION = 16;

export { PiContextSupersededError } from "./pi-context-budget";

interface Operation {
	// One pass prepares a context-hook input; its ready receipt records returned
	// managed messages. Dispatch is the provider-payload hook's admission to send.
	pass?: PiContextBudget;
	// role:timestamp keys of the latest pass's input messages, captured before
	// its handler ran. The handler rewrites the event's message array in place
	// (synthetic history, todo and system messages OMP never holds), so only
	// this snapshot can be compared with a late agent_end's messages (see
	// endBelongsToEarlierRun). Undefined when the input could not be read.
	inputKeys?: readonly string[];
	inputMessages?: readonly LkgInputSnapshot[];
	inputBranch?: {
		anchorId: string;
		anchorIndex: number;
		entryIds: readonly string[];
		messages: readonly LkgInputSnapshot[];
		/** Messages before this index are compared by key and entry ID only. */
		contentFrom: number;
	};
	// Byte identity of the first admitted full request of the latest pass, and
	// of its first admitted chained continuation. Provider retries must repeat
	// one of them exactly; a WebSocket continuation may fall back to a full SSE
	// request within the same pass.
	dispatchFields?: readonly LkgContentField[];
	chainDispatchFields?: readonly LkgContentField[];
	fullSent?: boolean;
	chainSent?: boolean;
	harmRows?: readonly PiHarmPreparedRow[];
	managedSignature?: string;
	cursorRoots?: readonly string[];
	refusalMessage?: string;
	preparedStructure?: PiPreparedStructure;
	foreignEvidence?: PiForeignEvidence;
	// Dropped parts of the latest pass whose native items Oh My Pi may replay;
	// the request must carry each one's placeholder (piNativeDropWireMismatch).
	nativeDrops?: readonly PiNativeDropExpectation[];
	// Recorded only for serializers that can chain through previous_response_id.
	preparedHistory?: PiPreparedHistory;
	retainedAfterEnd: boolean;
	// Whether the dispatch fence has already admitted a request for the latest pass.
	dispatched: boolean;
	started: boolean;
	ready: boolean;
	refused: boolean;
	ended: boolean;
}
const receiptMaps = new Set<Map<string | object, unknown>>();
export function clearPiContextReceipt(sessionId: string): void {
	for (const receipts of receiptMaps) receipts.delete(sessionId);
}

// Keep ownership guards outside the context callback's scope: a receipt can
// outlive that callback, but must not keep its event or message history alive.
function createPiContextOwnershipGuards(
	operations: Map<string | object, Operation>,
	key: string | object,
	active: Operation,
	budget: PiContextBudget,
	owner: Operation | undefined,
): {
	isOwned: () => boolean;
	isCurrent: () => boolean;
	assertOwner: () => void;
} {
	const sideTurn = budget.sideTurn;
	const signal = budget.signal;
	const isOwned = () =>
		sideTurn
			? operations.get(key) === owner
			: operations.get(key) === active && active.pass === budget;
	const isCurrent = () => isOwned() && (sideTurn || !active.ended);
	const assertOwner = () => {
		if (!isCurrent())
			throw new PiContextSupersededError(
				"Pi context pass superseded: no longer valid for this operation",
				active.ended
					? "agent_end"
					: operations.get(key) !== (sideTurn ? owner : active)
						? "operation replacement or cache eviction"
						: "newer context pass",
			);
		signal?.throwIfAborted();
	};
	return { isOwned, isCurrent, assertOwner };
}

function releasePiOperationPayloads(operation: Operation): void {
	operation.inputKeys = undefined;
	operation.inputMessages = undefined;
	operation.inputBranch = undefined;
	operation.dispatchFields = undefined;
	operation.chainDispatchFields = undefined;
	operation.fullSent = undefined;
	operation.chainSent = undefined;
	operation.harmRows = undefined;
	operation.managedSignature = undefined;
	operation.cursorRoots = undefined;
	operation.preparedStructure = undefined;
	operation.foreignEvidence = undefined;
	operation.nativeDrops = undefined;
	operation.preparedHistory = undefined;
}

function operationKey(ctx: ExtensionContext): string | object {
	return (
		ctx.sessionManager?.getSessionId?.() ?? ctx.sessionManager ?? "no-session"
	);
}

function servedSessionOf(ctx: ExtensionContext): string | undefined {
	try {
		const id = ctx.sessionManager?.getSessionId?.();
		return typeof id === "string" && id.length > 0 ? id : undefined;
	} catch {
		return undefined;
	}
}

/**
 * Hand the messages this hook returns to Pi to the served check. The OMP
 * dispatch fence can still refuse the request after this; that refusal is not
 * seen here, so the record then holds a request that was prepared but not sent.
 * Never throws.
 */
function finishPiServedRequest(
	sessionId: string,
	ctx: ExtensionContext,
	messages: readonly unknown[],
	compactionOff: () => boolean,
): void {
	try {
		commitServedRequest({
			sessionId,
			host: "pi",
			messages,
			providerID: ctx.model?.provider,
			modelID: ctx.model?.id,
			// Read inside this guard: resolving the project's settings can throw.
			compactionOff: compactionOff(),
		});
	} catch {
		// Measurement only; never let it affect the turn.
	}
}

function messageKey(message: unknown): string | undefined {
	if (!message || typeof message !== "object") return undefined;
	const { role, timestamp } = message as {
		role?: unknown;
		timestamp?: unknown;
	};
	return typeof role === "string" && typeof timestamp === "number"
		? `${role}:${timestamp}`
		: undefined;
}

/**
 * Oh My Pi (OMP) sends the extension `agent_end` notification detached, after its
 * post-turn maintenance (retry backoff, compaction, session_stop hooks). The
 * next run or scheduled continuation can therefore start, run its context
 * pass, and even dispatch before the previous run's end reaches this hook.
 * The event names no operation, so an end that arrives while the latest pass
 * has not been dispatched yet is attributed from evidence:
 * - `willContinue` says the agent continues, so a not-yet-dispatched pass is
 *   the continuation's own pass (or will be replaced by it);
 * - a pass whose input, as captured before its handler ran, holds a message
 *   the ended run never had (OMP clones messages, so role + timestamp
 *   identify them) was built for a later run.
 * After dispatch, the checks below also compare the host's current history and
 * entry ID with this pass's original input. Missing timestamps alone cannot
 * distinguish an earlier end from a run that removed its own messages at end.
 */
function endBelongsToEarlierRun(operation: Operation, event: unknown): boolean {
	if (!operation.pass || operation.dispatched) return false;
	const end = event as { willContinue?: unknown; messages?: unknown };
	if (end?.willContinue === true) return true;
	if (!operation.inputKeys || !Array.isArray(end?.messages)) return false;
	const ended = new Set<string>();
	for (const message of end.messages) {
		const key = messageKey(message);
		if (key) ended.add(key);
	}
	if (ended.size === 0) return false;
	return operation.inputKeys.some((key) => !ended.has(key));
}

function messageSnapshots(messages: unknown[]): LkgInputSnapshot[] | undefined {
	const snapshots: LkgInputSnapshot[] = [];
	for (const message of messages) {
		const id = messageKey(message);
		const fields = lkgContentFields(message);
		if (!id || !fields) return undefined;
		snapshots.push({ id, fields });
	}
	return snapshots.length ? snapshots : undefined;
}

/** Read the matching original block only if a stale native drop cannot be paired by its signature. */
function nativeDropOriginal(
	active: Operation,
	{ message, textOrdinal }: PiNativeDropExpectation,
): string | undefined {
	const prepared = active.harmRows?.[message];
	const key = messageKey(prepared);
	const snapshots = active.inputMessages;
	if (!key || !snapshots) return undefined;
	const matches = snapshots.filter((snapshot) => snapshot.id === key);
	if (matches.length !== 1) return undefined;
	type TextPart = { type?: string; text?: string };
	const texts = (row: unknown) => {
		const content = (row as { content?: unknown } | undefined)?.content;
		return Array.isArray(content)
			? (content.filter(
					(part: TextPart) =>
						part?.type === "text" && typeof part.text === "string",
				) as TextPart[])
			: [];
	};
	const original = texts(piHarmSnapshot(matches[0].fields));
	if (original.length !== prepared?.visible.length) return undefined;
	const text = original[textOrdinal]?.text;
	if (!text || active.harmRows?.some((row) => row.visible.includes(text)))
		return undefined;
	return text;
}

type BranchEntry = ReturnType<
	ExtensionContext["sessionManager"]["getBranch"]
>[number];

/**
 * The branch entries that become request messages, and the index of the first
 * one the newest compaction keeps. The host sends nothing before that index,
 * and Oh My Pi moves the bodies of those messages to disk: reading one loads it
 * into memory for good, and the next compaction serializes it again. On a
 * session of hundreds of megabytes that froze the process for seconds, so
 * messages before `contentFrom` are compared without their bodies. A branch
 * without a compaction, or whose kept entry is missing, has no such part.
 */
function readBranchMessages(ctx: ExtensionContext): {
	entries: BranchEntry[];
	contentFrom: number;
} {
	const branch = ctx.sessionManager.getBranch();
	let keptIndex = 0;
	for (let index = branch.length - 1; index >= 0; index--) {
		const entry = branch[index];
		if (entry?.type !== "compaction") continue;
		const kept = branch.findIndex(({ id }) => id === entry.firstKeptEntryId);
		keptIndex = kept < 0 ? 0 : Math.min(kept, index);
		break;
	}
	const entries: BranchEntry[] = [];
	let contentFrom = 0;
	branch.forEach((entry, index) => {
		if (entry.type !== "message" && entry.type !== "custom_message") return;
		entries.push(entry);
		if (index < keptIndex) contentFrom = entries.length;
	});
	return { entries, contentFrom };
}

/**
 * The context message a branch entry becomes, or undefined when it has none.
 * Before `contentFrom` only its key is right: its content is never touched.
 */
function branchEntryMessage(
	entry: BranchEntry,
	index: number,
	contentFrom: number,
): unknown {
	if (entry.type === "message") return entry.message;
	if (entry.type !== "custom_message") return undefined;
	// Oh My Pi restores custom entries as role/content/timestamp plus metadata.
	// Compare their typed field values with the messages captured before
	// context rewriting; dropping custom entries would hide changed history.
	const attribution = (entry as { attribution?: unknown }).attribution;
	const timestamp = new Date(entry.timestamp).getTime();
	if (
		!Number.isFinite(timestamp) ||
		!entry.customType ||
		(attribution !== undefined &&
			attribution !== "agent" &&
			attribution !== "user")
	)
		return undefined;
	if (index < contentFrom) return { role: "custom", timestamp };
	if (typeof entry.content !== "string" && !Array.isArray(entry.content))
		return undefined;
	return {
		role: "custom",
		customType: entry.customType,
		content: entry.content,
		display: entry.display,
		details: entry.details,
		attribution,
		timestamp,
	};
}

/**
 * Whether `messages` starts `expected`: every key matches, and from
 * `contentFrom` on the content too. Keys are checked first, so a different
 * message is found before any body is read.
 */
function startsWithMessages(
	expected: readonly LkgInputSnapshot[],
	messages: readonly unknown[],
	contentFrom: number,
): boolean {
	if (messages.length > expected.length) return false;
	for (let index = 0; index < messages.length; index++) {
		const key = messageKey(messages[index]);
		if (!key || key !== expected[index]?.id) return false;
	}
	const compared = messages.slice(contentFrom);
	if (!compared.length) return true;
	const snapshots = messageSnapshots(compared);
	return (
		!!snapshots &&
		exactReusablePrefix(snapshots, expected.slice(contentFrom)) ===
			snapshots.length
	);
}

/** Where a pass's input sits on the branch, if the branch starts that input. */
function inputBranch(
	ctx: ExtensionContext,
	inputs: readonly LkgInputSnapshot[],
): Operation["inputBranch"] {
	try {
		const { entries, contentFrom } = readBranchMessages(ctx);
		const anchorId = entries.at(-1)?.id;
		if (
			!anchorId ||
			entries.length > inputs.length ||
			!startsWithMessages(
				inputs,
				entries.map((entry, index) =>
					branchEntryMessage(entry, index, contentFrom),
				),
				contentFrom,
			)
		)
			return undefined;
		return {
			anchorId,
			anchorIndex: entries.length - 1,
			entryIds: entries.map((entry) => entry.id),
			messages: inputs,
			contentFrom,
		};
	} catch {
		return undefined;
	}
}

/**
 * Whether an end's messages are exactly `input` followed by one failed
 * assistant message that `input` does not hold: the attempt Oh My Pi removes
 * from the active context before it retries.
 */
function endsWithFailedAttempt(
	input: readonly LkgInputSnapshot[],
	messages: readonly unknown[],
	contentFrom: number,
): boolean {
	if (messages.length !== input.length + 1) return false;
	const last = messages.at(-1) as
		| { role?: unknown; stopReason?: unknown }
		| undefined;
	const lastKey = messageKey(last);
	return (
		last?.role === "assistant" &&
		(last.stopReason === "error" || last.stopReason === "aborted") &&
		!!lastKey &&
		!input.some((message) => message.id === lastKey) &&
		startsWithMessages(input, messages.slice(0, -1), contentFrom)
	);
}

/** Without a dispatch receipt, only the matching main branch's reply can acknowledge a pass. */
function mainResponseConfirmsPass(
	operation: Operation,
	event: unknown,
	ctx: ExtensionContext,
): boolean {
	const input = operation.inputBranch;
	const messages = (event as { messages?: unknown } | undefined)?.messages;
	if (!input || !Array.isArray(messages)) return false;
	try {
		const { entries, contentFrom } = readBranchMessages(ctx);
		const entry = entries.at(-1);
		const reply = entry?.type === "message" ? entry.message : undefined;
		const key = messageKey(reply);
		return (
			entries.length === input.messages.length + 1 &&
			input.entryIds.every((id, index) => entries[index]?.id === id) &&
			startsWithMessages(
				input.messages,
				entries
					.slice(0, -1)
					.map((entry, index) => branchEntryMessage(entry, index, contentFrom)),
				contentFrom,
			) &&
			reply?.role === "assistant" &&
			reply.stopReason === "stop" &&
			key !== undefined &&
			!input.messages.some((row) => row.id === key) &&
			messageKey(messages.at(-1)) === key
		);
	} catch {
		return false;
	}
}

/**
 * Keep a dispatched pass's receipt (the record that admits its provider
 * requests) when a delayed end describes only an earlier transcript, or the
 * failed attempt that the run this pass prepared is retrying.
 * The shorter-transcript proof counts only while a start is outstanding
 * (`startOutstanding`); the failed-attempt proof does not need one.
 */
function dispatchedEndBelongsToEarlierRun(
	operation: Operation,
	event: unknown,
	ctx: ExtensionContext,
	startOutstanding: boolean,
): boolean {
	if (
		!operation.dispatched ||
		!operation.started ||
		!operation.ready ||
		!operation.pass?.completed ||
		operation.refused ||
		operation.pass.abandoned ||
		!operation.inputBranch
	)
		return false;
	try {
		// An idle session cannot keep this receipt: an aborted run can leave its
		// input intact while a cancelled provider callback is still unwinding.
		// Being busy does not prove identity; the entry ID and content must match.
		if (ctx.isIdle() !== false) return false;
		const prepared = operation.inputBranch;
		const { entries, contentFrom } = readBranchMessages(ctx);
		// A compaction since the pass was prepared can only move this forward. An
		// entry the pass had no ID for is always compared by content.
		const comparedFrom = Math.min(
			Math.max(contentFrom, prepared.contentFrom),
			prepared.entryIds.length,
		);
		const end = event as { messages?: unknown; willContinue?: unknown };
		const messages = end?.messages;
		if (
			!Array.isArray(messages) ||
			!messages.length ||
			entries.length !== prepared.messages.length ||
			entries[prepared.anchorIndex]?.id !== prepared.anchorId ||
			// Without their content, older messages are the same only when the
			// branch still holds the same entries.
			prepared.entryIds.some(
				(id, index) => index < comparedFrom && entries[index]?.id !== id,
			) ||
			!startsWithMessages(
				prepared.messages,
				entries.map((entry, index) =>
					branchEntryMessage(entry, index, comparedFrom),
				),
				comparedFrom,
			)
		)
			return false;
		// The end of a failed attempt that Oh My Pi retries. Since Oh My Pi
		// 18.18.2 an extension receives agent_start and agent_end in order, but
		// context and before_provider_request at once. A slow handler can then
		// hold the failed run's end until the retry's pass was prepared and sent,
		// with the retry's own agent_start queued behind that end, so no start is
		// outstanding here. The provider layer may still resend that request.
		// `willContinue` alone is no proof: it says only that some run follows,
		// and the run ending may be the one this dispatched pass prepared, having
		// already sent its reply. The end must hold exactly this pass's input plus
		// one trailing failed assistant message that the input lacks. Oh My Pi
		// removes that message before it retries, and the host branch (checked
		// above) must still equal the input, so the failed message was not kept.
		// Two runs fit: a late end of the attempt before this pass's retry, or
		// this pass's own failed attempt ending on time, its retry still to come.
		// Either way the next request comes from that retry, which runs its own
		// context pass, or is a provider resend of the request this pass prepared,
		// which is still checked against this pass's managed messages. A run's real end carries no
		// `willContinue` and still ends the operation.
		if (
			end.willContinue === true &&
			endsWithFailedAttempt(prepared.messages, messages, comparedFrom)
		)
			return true;
		if (!startOutstanding) return false;
		// Every ended message must equal the corresponding original input message,
		// with fewer messages in the end than in that input. Ending this pass's own
		// run either retains the input (not shorter), changes the host's last entry
		// or content by pruning/compacting, or leaves the session idle.
		// This pass's saved session entry must correspond to a message newer than
		// agent_end's message prefix. Oh My Pi may persist a goal preface before
		// its continuation; that preface entry ID proves the newer input stayed
		// on the same branch while the final continuation entry arrived.
		return (
			messages.length <= prepared.anchorIndex &&
			messages.length < prepared.messages.length &&
			startsWithMessages(prepared.messages, messages, comparedFrom)
		);
	} catch {
		return false;
	}
}

function inputMessageKeys(event: {
	readonly messages?: unknown;
}): string[] | undefined {
	try {
		const messages = event.messages;
		if (!Array.isArray(messages)) return undefined;
		const keys: string[] = [];
		for (const message of messages) {
			const key = messageKey(message);
			if (key) keys.push(key);
		}
		return keys;
	} catch {
		// An unreadable input cannot attribute an end; the end then applies.
		return undefined;
	}
}

/**
 * Pi catches context-hook exceptions and continues with its original messages.
 * Failed preparation refuses the operation, but user cancellation ends quietly.
 * A refusal entry is display-only, never a model message.
 */
export function registerPiGuardedContext(
	pi: ExtensionAPI,
	handler: (
		event: ContextEvent,
		ctx: ExtensionContext,
		budget: PiContextBudget,
	) =>
		| Promise<{ messages: ContextEvent["messages"] } | undefined>
		| Promise<void>,
	options: {
		compactionOff?: (ctx: ExtensionContext) => boolean;
		onPassStart?: (sessionId: string, budget: PiContextBudget) => void;
		onMainDispatch?: (budget: PiContextBudget) => void;
		onRefusal?: (
			ctx: ExtensionContext,
			budget: PiContextBudget,
			message: string,
			isCurrent: () => boolean,
		) => void;
	} = {},
): void {
	const operations = new Map<string | object, Operation>();
	const sideSessions = new Map<
		string | object,
		{ contexts: number; sides: number }
	>();
	receiptMaps.add(operations);
	// Keep the dispatch backstop disabled for previously observed side sessions
	// after cache eviction or reload: OMP still erases side-request attribution.
	// Only per-turn completion records are invalidated by cache cleanup.
	const newOperation = (): Operation => ({
		retainedAfterEnd: false,
		dispatched: false,
		started: false,
		ready: false,
		refused: false,
		ended: false,
	});
	// Lifecycle notifications seen per session. A run emits one agent_start and
	// one agent_end, so ends catching up with starts means the start of the run
	// that owns a misattributed pass has not been delivered yet.
	const lifecycle = new Map<
		string | object,
		{ starts: number; ends: number }
	>();
	// Cache eviction and session cleanup reset the counts with the receipts.
	receiptMaps.add(lifecycle);
	const lifecycleCounts = (key: string | object) => {
		let counts = lifecycle.get(key);
		if (!counts) {
			counts = { starts: 0, ends: 0 };
			lifecycle.set(key, counts);
		}
		return counts;
	};
	const fenceEnabled = resolvePiHarnessKind() === "omp";
	const ompVersion = fenceEnabled ? resolveOmpHostVersion() : undefined;
	// Oh My Pi 18.4.4 first emits the completed assistant event needed to check a follow-up.
	const beforeAssistantMessage = ompVersionBefore(ompVersion, [18, 4, 4]);
	// When this hook throws, OMP retains its original message array rather than
	// a newer pass's prepared messages. Mark that unprepared array so it cannot
	// use the newer pass's completion record. Each session retains its newest
	// 32 nonces across successful context passes; receipt cleanup retires them too.
	const unsendableNonces = new Map<string | object, Set<string>>();
	receiptMaps.add(unsendableNonces);
	const structureWarnings = new Map<string | object, boolean>();
	receiptMaps.add(structureWarnings);
	const sentDifferences = new Map<string | object, Set<string>>();
	receiptMaps.add(sentDifferences);
	const imageTrimNotices = new Map<string | object, boolean>();
	receiptMaps.add(imageTrimNotices);
	const foreignNotices = new Map<string | object, boolean>();
	receiptMaps.add(foreignNotices);
	// Sessions whose auto-learn capture refusal has been logged.
	const captureNotices = new Map<string | object, boolean>();
	receiptMaps.add(captureNotices);
	const foreignIndexes = new Map<string | object, PiForeignSessionIndex>();
	receiptMaps.add(foreignIndexes);
	// What the latest admitted managed request carried and the response the
	// provider returned to it. It outlives operations: Oh My Pi's automatic
	// continuations (todo reminders, follow-up prompts) start new runs that
	// chain from the previous run's last response. A fresh process has none.
	const chains = new Map<string | object, PiChainState>();
	receiptMaps.add(chains);
	const refuse = (
		ctx: ExtensionContext,
		budget: PiContextBudget,
		reason: unknown,
		isCurrent: () => boolean,
		abort = true,
		missingCodexResponse = false,
	): string => {
		if (!isCurrent()) {
			log(
				`[magic-context][pi] DISCARDED CONTEXT RESULT ${budget.diagnostic()}`,
				reason,
			);
			return RETRY_MESSAGE;
		}
		budget.abandoned = true;
		budget.recovery =
			budget.recovery === "not attempted"
				? "no managed result; refused"
				: budget.recovery;
		const identityConflict = findPiTagIdentityConflict(reason);
		const retryMessage =
			missingCodexResponse && ompVersion && beforeAssistantMessage
				? `Magic Context could not safely prepare this turn because Oh My Pi ${ompVersion} does not support checking ChatGPT (Codex) WebSocket follow-ups. Run \`omp update\` or turn off WebSockets with \`omp config set providers.openaiWebsockets off\`. Sending your message again works for this turn.`
				: RETRY_MESSAGE;
		const message = identityConflict
			? `${identityConflict.message}. ${budget.diagnostic()}`
			: reason instanceof PiDegradedPassError
				? `${reason.message} ${budget.diagnostic()}`
				: reason instanceof PiContextDeadlineError &&
						budget.recovery === PI_LATE_LKG_RECOVERY
					? `${RETRY_MESSAGE} ${budget.diagnostic()}`
					: `${retryMessage} ${budget.diagnostic()} (${reason instanceof Error ? reason.message : String(reason)})`;
		// Keep the guidance outside the quoted diagnostic so `doctor --issue` preserves it.
		if (retryMessage !== RETRY_MESSAGE)
			log(
				`[magic-context][pi] CONTEXT REFUSED ${retryMessage}`,
				message.slice(retryMessage.length + 1),
			);
		else log("[magic-context][pi] CONTEXT REFUSED", message);
		try {
			ctx.ui?.notify(message, "error");
		} catch (error) {
			log("[magic-context][pi] refusal notice failed", error);
		}
		try {
			pi.appendEntry(ENTRY_TYPE, { message });
		} catch (error) {
			log("[magic-context][pi] refusal entry failed", error);
		} finally {
			if (abort && !budget.sideTurn) ctx.abort();
		}
		// Refusal bookkeeping must stay in memory here. Diagnostic storage work
		// must be queued, never performed on the synchronous payload dispatch stack.
		try {
			options.onRefusal?.(ctx, budget, message, isCurrent);
		} catch (error) {
			log("[magic-context][pi] refusal diagnostic failed", error);
		}
		return message;
	};
	if (fenceEnabled) {
		pi.on("agent_start", (_event, ctx) => {
			const key = operationKey(ctx);
			lifecycleCounts(key).starts++;
			const pending = operations.get(key);
			// OMP forwards lifecycle events asynchronously. A preceding extension
			// can delay agent_start until this run's context pass has already finished.
			// Adopt that pass on its first start, not a receipt from an earlier run.
			const active =
				pending && !pending.started && !pending.ended
					? pending
					: newOperation();
			active.started = true;
			operations.set(key, active);
		});
		pi.on("agent_end", (event, ctx) => {
			const key = operationKey(ctx);
			const lifecycleSeen = lifecycleCounts(key);
			// An end without a delivered start (the extension loaded mid-run, or
			// the counts were reset) must not leave ends ahead of starts: every
			// later kept pass would then look unstarted and be adoptable by a
			// new run's start.
			lifecycleSeen.ends = Math.min(
				lifecycleSeen.ends + 1,
				lifecycleSeen.starts,
			);
			const counts = sideSessions.get(key);
			if (counts)
				log(
					`[magic-context][pi] OMP context counts session=${String(key)} side_contexts=${counts.sides} context_passes=${counts.contexts} dispatch_fence=${counts.sides ? "latched off" : "on"}`,
				);
			const operation = operations.get(key);
			if (operation) {
				if (
					endBelongsToEarlierRun(operation, event) ||
					dispatchedEndBelongsToEarlierRun(
						operation,
						event,
						ctx,
						lifecycleSeen.starts > lifecycleSeen.ends,
					)
				) {
					if (operation.dispatched) operation.retainedAfterEnd = true;
					// The pass belongs to a run whose own start may still be in flight.
					// Let that late start adopt the operation instead of erasing it.
					if (lifecycleSeen.starts <= lifecycleSeen.ends)
						operation.started = false;
					log(
						`[magic-context][pi] agent_end attributed to an earlier run; keeping the latest context pass session=${String(key)} ${operation.pass?.diagnostic() ?? ""}`,
					);
					return;
				}
				if (
					options.onMainDispatch &&
					sideSessions.get(key)?.sides &&
					operation.pass?.completed &&
					operation.ready &&
					!operation.refused &&
					!operation.pass.isCancelled() &&
					mainResponseConfirmsPass(operation, event, ctx)
				)
					options.onMainDispatch(operation.pass);
				operation.ended = true;
				operation.ready = false;
				// A completed run is no longer dispatchable. Keep its small lifecycle
				// and budget state for diagnostics, not its conversation snapshots.
				releasePiOperationPayloads(operation);
			}
		});
		// Oh My Pi awaits this event for each finalized main-agent assistant message,
		// before the message joins context and before the next provider request. It
		// is OMP-only and absent from stock Pi's typed event map. Bind the response
		// ID to the managed request admitted just before it; any other outcome
		// (no admitted request, an error, a length cut-off, no stored output items)
		// leaves nothing to continue from.
		(
			pi.on as (
				event: string,
				handler: (event: unknown, ctx: ExtensionContext) => void,
			) => void
		)("assistant_message", (event, ctx) => {
			const key = operationKey(ctx);
			try {
				const awaiting = chains.get(key)?.awaiting;
				const response = piChainResponse(
					(event as { message?: unknown } | undefined)?.message,
				);
				if (awaiting && response)
					chains.set(key, { anchor: { ...awaiting, ...response } });
				else chains.delete(key);
			} catch {
				chains.delete(key);
			}
		});
		// OMP supplies session identity, but no provider-attempt ID. The latest
		// context pass is the receipt for this operation, including payload retries.
		// No awaits or database access are allowed in this synchronous backstop.
		// Only a structural mismatch with candidate foreign text rows may lazily
		// compare host entry fields by value, hashing only new/changed renderings
		// and bounded candidate text against old fingerprints. There is no hashing
		// to detect changes; matching requests never read/hash session history.
		pi.on("before_provider_request", (event, ctx) => {
			const payload = (event as { payload?: unknown }).payload;
			// Captions belong to a tool step, not to the session's managed request.
			// Let them through before reading or changing the operation they overlap.
			// Every check reads the request without the zero-width spaces the host
			// broke tags with. The copy is made once, and only when there are any;
			// `payload` itself is what is sent.
			const seen = piWithoutMarkupSpaces(payload);
			if (isOmpStepSummaryRequest(seen)) return;
			const key = operationKey(ctx);
			// OMP's auto-learn capture agent resends the session's raw history,
			// never prepared by a context pass, through this session's hook after
			// the run ends. It belongs to no operation of this session, so refuse it
			// before reading or changing any operation, and quietly: it is not a
			// turn of this session, so it gets no refusal entry or notice here.
			// Sessions whose dispatch check is off send it unmanaged, as they send
			// every request: compaction is off, or OMP has run a side turn (such as
			// its fork title) in this session, which switches the check off below.
			if (isOmpUnmanagedCaptureRequest(seen)) {
				if (options.compactionOff?.(ctx) || sideSessions.get(key)?.sides)
					return;
				if (!captureNotices.has(key)) {
					captureNotices.set(key, true);
					log(
						`[magic-context][pi] OMP auto-learn capture refused for session=${String(key)}: it sends the raw conversation, which Magic Context does not manage; auto-learn capture stays off while Magic Context manages this session`,
					);
				}
				return piRefusedPayload(PI_OMP_CAPTURE_REFUSAL);
			}
			const cancelledOperation = operations.get(key);
			const signal = (ctx as { signal?: AbortSignal }).signal;
			if (signal ? signal.aborted : cancelledOperation?.pass?.isCancelled()) {
				cancelledOperation?.pass?.cancel();
				if (cancelledOperation) cancelledOperation.ready = false;
				return piRefusedPayload(
					"Magic Context request cancelled before provider dispatch.",
				);
			}
			if (options.compactionOff?.(ctx)) {
				// An unmanaged request now owns the provider's latest response.
				chains.delete(key);
				return;
			}
			// OMP erases the ephemeral request's attribution before this hook. Its
			// abort API is session-wide, so after seeing OMP's attributed reminder
			// and prompt in a context event we cannot safely abort any payload here.
			// Every other session still requires a completed managed context pass,
			// even when we do not recognize the provider's body format.
			if (sideSessions.get(key)?.sides) return;
			const nonces = unsendableNonces.get(key);
			// Most sessions have no superseded payloads. Do not serialize their
			// potentially multi-megabyte conversation just to inspect an empty set.
			if (nonces?.size) {
				let serializedPayload: string | undefined;
				try {
					serializedPayload = JSON.stringify(payload);
				} catch {
					const budget = new PiContextBudget();
					budget.stage = "provider dispatch";
					return piRefusedPayload(
						refuse(
							ctx,
							budget,
							`provider payload could not be inspected; ${piDispatchShape(payload, ctx.model?.api)}`,
							() => true,
							false,
						),
					);
				}
				if (
					serializedPayload &&
					[...nonces].some((nonce) => serializedPayload.includes(nonce))
				) {
					// Preserve the replacement context pass's completion record: this
					// refusal applies only to the older, marked request.
					const budget = new PiContextBudget();
					budget.stage = "provider dispatch";
					const message = refuse(
						ctx,
						budget,
						`superseded context fallback is not a managed request; ${piDispatchShape(payload, ctx.model?.api)}`,
						() => true,
						false,
					);
					return piRefusedPayload(message);
				}
			}
			// OMP also invokes this send hook for advisor agents. They review separate,
			// formatted session updates rather than the main conversation, so they
			// neither need nor establish a completed main-context pass.
			if (isOmpAdvisorRequest(seen)) return;
			let operation = operations.get(key);
			if (!operation) {
				operation = newOperation();
				operations.set(key, operation);
			}
			const active = operation;
			const budget = active.pass ?? new PiContextBudget();
			return admitDispatch(payload, seen, ctx, key, active, budget);
		});

		/** `seen` is `payload` as the checks read it (piWithoutMarkupSpaces). */
		function admitDispatch(
			payload: unknown,
			seen: unknown,
			ctx: ExtensionContext,
			key: string | object,
			active: Operation,
			budget: PiContextBudget,
			restored?: { error?: Error },
		): object | undefined {
			const signal = (ctx as { signal?: AbortSignal }).signal;
			const isCurrent = () =>
				operations.get(key) === active && (!restored || active.pass === budget);
			// OMP assigns the full input after its request hook returns. A late
			// replacement must not admit or mark a newer pass as refused.
			if (restored && !isCurrent()) return piRefusedPayload(RETRY_MESSAGE);
			// Later callbacks for an already-refused context pass must still block serialization.
			// Emit one notice, rather than wrapping the previous "provider dispatch"
			// stage into itself on each attempt and repeatedly asking for a resend.
			if (active.refused && active.pass === budget) {
				return piRefusedPayload(active.refusalMessage ?? RETRY_MESSAGE);
			}
			let missingCodexResponse = false;
			let refusalOrigin: "agent_end" | undefined;
			try {
				if (restored && (signal ? signal.aborted : budget.isCancelled()))
					throw new Error("request cancelled before full input was restored");
				if (!active.pass)
					throw new Error("no context pass ran for this operation");
				// Judge this operation's latest pass from operation state only, not
				// through the pass's assertOwner guard. That guard reports any lost
				// ownership as a supersession, including an end it cannot attribute,
				// and turned those into visible refusals of the current turn. A pass
				// replaced by a newer one is never read here. An unfinished pass is
				// not a receipt, and past PI_CONTEXT_BUDGET.outcomeMs it can no
				// longer become one.
				if (
					!budget.completed &&
					(budget.abandoned || budget.charged() >= PI_CONTEXT_BUDGET.outcomeMs)
				)
					throw new PiContextDeadlineError(budget.diagnostic());
				// A context result completed before the preparation deadline remains
				// valid on provider retries until refusal or the end of its own run.
				if (active.ended) {
					refusalOrigin = "agent_end";
					throw new Error(
						"the run that owned the latest context pass has ended; no managed result for this request",
					);
				}
				if (
					!budget.completed ||
					!active.ready ||
					active.refused ||
					budget.abandoned
				)
					throw new Error("context pass ran without a managed context receipt");
				// A chained continuation sends only the items appended after a stored
				// response. Check it as the full request the provider will process:
				// the previous admitted request's input, that request's response, then
				// this frame's items. The checks below then run on that expansion
				// exactly as they run on a full request; only the retry byte identity
				// stays on the frame actually sent. OMP's trailing Juice item is no
				// part of the conversation and is left out of every check but that one.
				const managed = piWithoutOmpJuice(seen, ctx.model);
				const chained = piChainedRequest(managed);
				let checked: unknown = managed;
				let chainInput: readonly unknown[] | undefined;
				let difference = restored?.error
					? { kind: "restored input", detail: restored.error.message }
					: undefined;
				if (chained) {
					// The host goes on with what this returns, so it is made of the
					// request as it is.
					if (active.preparedHistory?.sendImageTailFull)
						return piRestoreCodexFullInput(
							piWithoutOmpJuice(payload, ctx.model) as Record<string, unknown>,
							(full, error) =>
								admitDispatch(
									full,
									piWithoutMarkupSpaces(full),
									ctx,
									key,
									active,
									budget,
									{ error },
								),
						);
					const expanded = piExpandChainedRequest(
						managed as Record<string, unknown>,
						chained,
						chains.get(key)?.anchor,
						active.preparedHistory,
						{
							current: active.pass,
							resend: active.chainSent === true,
							includeKnownDifference: true,
							// The two APIs the host continues a stored response on.
							cwd: ["openai-codex-responses", "openai-responses"].includes(
								String(ctx.model?.api),
							)
								? ctx.cwd
								: undefined,
						},
					);
					if ("refusal" in expanded) {
						missingCodexResponse =
							expanded.refusal === PI_CHAIN_NO_COMPLETED_RESPONSE &&
							ctx.model?.api === "openai-codex-responses";
						throw new Error(
							`provider request does not match this pass's managed dispatch (chained continuation: ${expanded.refusal})`,
						);
					}
					// The stored reply can hold such spaces, too: a model repeats them.
					checked = piWithoutMarkupSpaces(expanded.payload);
					chainInput = expanded.input;
					if (expanded.difference)
						difference = {
							kind: "chained continuation",
							detail: `provider request does not match this pass's managed dispatch (chained continuation: ${expanded.difference})`,
						};
				}
				const comparison = piCompareDispatch(
					payload,
					checked,
					active,
					ctx.model?.api,
					!!chained,
					difference,
					(counts) => {
						if (imageTrimNotices.has(key)) return;
						imageTrimNotices.set(key, true);
						log(
							`[magic-context][pi] OMP provider images trimmed: planned=${counts.planned} actual=${counts.actual} trimmed=${counts.trimmed}`,
						);
					},
				);
				const { fields, nativeDrop, skipReason, foreign } = comparison;
				difference = comparison.difference;
				if (!difference && skipReason && !structureWarnings.has(key)) {
					structureWarnings.set(key, true);
					log(
						`[magic-context][pi] OMP structural comparison skipped: ${skipReason}; stale prepared requests are not detected on this pass; session=${String(key)}`,
					);
				}
				if (foreign && !foreignNotices.has(key)) {
					foreignNotices.set(key, true);
					const { count, chars, before } = foreign;
					log(
						`[magic-context][pi] foreign context rows accepted: count=${count} chars=${chars} beforePreparedRow0=${before[0] ?? -1} beforePreparedRow1=${before[1] ?? -1} beforePreparedRow2=${before[2] ?? -1} beforePreparedRow3=${before[3] ?? -1}; inserted by another extension after Magic Context's pass, outside managed history`,
					);
				}
				const body = checked as { messages?: unknown; input?: unknown };
				if (difference) {
					const cursor =
						ctx.model?.api === "cursor-agent"
							? piCursorConversation(checked)
							: undefined;
					const replay =
						nativeDrop?.replayedChars ??
						(nativeDrop
							? piNativeDropWireDifference(
									checked,
									active.nativeDrops,
									(drop) => nativeDropOriginal(active, drop),
								)?.replayedChars
							: undefined);
					const harm = piDispatchHarm({
						payload: checked,
						prepared: active.harmRows,
						before: active.inputMessages,
						contextWindow: ctx.model?.contextWindow,
						kiro: active.preparedStructure?.kiro,
						unknownConversation: fields === undefined,
						knownCursorRoot: cursor?.rootIds.some((id) =>
							active.cursorRoots?.includes(id),
						),
						nativeReplayChars: replay,
					});
					if (harm) {
						logPiDispatchMismatch(
							checked,
							active.preparedStructure,
							difference.detail,
							log,
							{ harm },
						);
						throw new Error(difference.detail);
					}
					let notices = sentDifferences.get(key);
					if (!notices) {
						notices = new Set();
						sentDifferences.set(key, notices);
					}
					if (
						notices.size < MAX_SENT_DIFFERENCES_PER_SESSION &&
						!notices.has(difference.kind)
					) {
						notices.add(difference.kind);
						logPiDispatchMismatch(
							checked,
							active.preparedStructure,
							difference.detail,
							log,
							{
								sent: { kind: difference.kind, sessionId: String(key) },
							},
						);
					}
				}
				// Record the host's last message entry ID once that prompt is persisted,
				// only if its history exactly matches the input captured before rewriting.
				// This reads in-memory history, never SQLite or provider payload bytes.
				if (
					!active.dispatched &&
					active.inputMessages &&
					(!active.inputBranch ||
						active.inputBranch.anchorIndex < active.inputMessages.length - 1)
				) {
					const previous = active.inputBranch;
					const persisted = inputBranch(ctx, active.inputMessages);
					if (
						!previous ||
						(persisted &&
							persisted.anchorIndex > previous.anchorIndex &&
							persisted.entryIds[previous.anchorIndex] === previous.anchorId)
					)
						active.inputBranch = persisted;
				}
				if (chained && !active.chainSent) {
					active.chainDispatchFields = fields;
					active.chainSent = true;
				} else if (!chained && !active.fullSent) {
					active.dispatchFields = fields;
					active.fullSent = true;
				}
				active.dispatched = true;
				// This request now owns the provider's next response. Record what it
				// carried so a continuation of that response can be expanded and checked.
				// Only this pass may keep using the previous response, for a retry.
				const chain = chains.get(key);
				if (chain?.anchor && active.pass)
					chain.anchor.supersededBy ??= active.pass;
				// Store the host's actual input, not the version with zero-width spaces
				// stripped for comparison. The next expansion reads the provider's copy.
				const actual = (
					seen === payload ? managed : piWithoutOmpJuice(payload, ctx.model)
				) as typeof body;
				const sentInput =
					(chained &&
					seen !== payload &&
					chain?.anchor &&
					Array.isArray(actual?.input)
						? [
								...chain.anchor.input,
								...chain.anchor.responseItems,
								...actual.input,
							]
						: chainInput) ??
					(Array.isArray(actual?.input) && actual.messages === undefined
						? [...actual.input]
						: undefined);
				if (sentInput && piChainCapableApi(ctx.model?.api))
					chains.set(key, {
						anchor: chain?.anchor,
						awaiting: { input: sentInput, prepared: active.preparedHistory },
					});
				else chains.delete(key);
				if (!difference && !skipReason) options.onMainDispatch?.(budget);
			} catch (error) {
				if (signal ? signal.aborted : budget.isCancelled(error)) {
					budget.cancel();
					active.ready = false;
					return piRefusedPayload(
						"Magic Context request cancelled before provider dispatch.",
					);
				}
				active.refused = true;
				// Report what invalidated the prepared result and the last preparation
				// stage it reached, rather than blaming a writer lock during dispatch.
				budget.stage = refusalOrigin
					? `provider dispatch (origin=${refusalOrigin}; context stage=${budget.stage})`
					: "provider dispatch";
				const reason = new Error(
					`${error instanceof Error ? error.message : String(error)}; ${piDispatchShape(payload, ctx.model?.api)}`,
				);
				active.refusalMessage = refuse(
					ctx,
					budget,
					reason,
					isCurrent,
					false,
					missingCodexResponse,
				);
				return piRefusedPayload(active.refusalMessage);
			}
		}
	}
	// Stock Pi has no managed-shape fence, but a failed preparation must
	// not fall through its exception-swallowing request hook either.
	if (!fenceEnabled) {
		pi.on("before_provider_request", (_event, ctx) => {
			const operation = operations.get(operationKey(ctx));
			return operation?.refused
				? piRefusedPayload(operation.refusalMessage ?? RETRY_MESSAGE)
				: undefined;
		});
	}
	if (legacyTui) {
		const { Text } = legacyTui;
		pi.registerEntryRenderer?.<{ message: string }>(
			ENTRY_TYPE,
			(entry) => new Text(entry.data?.message ?? RETRY_MESSAGE, 0, 0),
		);
	}
	pi.on("context", async (event, ctx) => {
		// A dump is a read-only snapshot, not a provider preparation. In particular,
		// do not allocate an operation, claim a generation, or enter SQLite here.
		if (fenceEnabled && isOmpDumpContext()) return { messages: event.messages };
		const budget = new PiContextBudget();
		// Pi's context signal is a live getter. Retain this pass's signal even
		// after the session goes idle or a replacement run starts.
		budget.signal =
			(event as { signal?: AbortSignal }).signal ??
			(ctx as { signal?: AbortSignal }).signal;
		budget.sideTurn = fenceEnabled && isOmpSideContext(event);
		const key = operationKey(ctx);
		if (fenceEnabled) {
			let counts = sideSessions.get(key);
			if (!counts) {
				counts = { contexts: 0, sides: 0 };
				sideSessions.set(key, counts);
			}
			counts.contexts++;
			if (budget.sideTurn && ++counts.sides === 1)
				log(
					`[magic-context][pi] OMP dispatch fence disabled for session ${String(key)}: verified ephemeral context; session-wide abort cannot distinguish provider operations (side_contexts=${counts.sides} context_passes=${counts.contexts})`,
				);
		}
		// Only a side turn compares against the main operation it started beside.
		// Native passes must never retain their predecessor through this guard.
		const owner = budget.sideTurn ? operations.get(key) : undefined;
		let operation = operations.get(key);
		if (budget.sideTurn || !operation || operation.ended || !fenceEnabled) {
			operation = newOperation();
			if (!budget.sideTurn) operations.set(key, operation);
		}
		const active = operation;
		active.pass = budget;
		releasePiOperationPayloads(active);
		active.retainedAfterEnd = false;
		active.dispatched = false;
		active.ready = false;
		// A refusal aborts the run it was raised in. A later pass on the same
		// operation (its run's start or the previous end not delivered yet) is
		// new work and earns its own receipt; the refused pass stays abandoned.
		active.refused = false;
		active.refusalMessage = undefined;
		// The served check (served-check.ts) records the main conversation's
		// requests only; a side turn is a separate request beside it.
		const servedSessionId = budget.sideTurn ? undefined : servedSessionOf(ctx);
		if (servedSessionId) beginServedRequest(servedSessionId);
		const { isOwned, isCurrent, assertOwner } = createPiContextOwnershipGuards(
			operations,
			key,
			active,
			budget,
			owner,
		);
		budget.assertOwner = assertOwner;
		if (typeof key === "string") options.onPassStart?.(key, budget);
		try {
			// Do not start storage work for the post-tool context hook that Pi may
			// invoke while the cancelled run is unwinding.
			budget.assertOutcome();
			// Snapshot the input before the handler rewrites it in place. Reading
			// here, not on the hook's unguarded prefix, keeps a throwing messages
			// getter on the refusal path.
			let inputs: readonly LkgInputSnapshot[] | undefined;
			if (fenceEnabled && !budget.sideTurn) {
				active.inputKeys = inputMessageKeys(event);
				inputs = messageSnapshots(event.messages);
				active.inputMessages = inputs;
				let index = foreignIndexes.get(key);
				if (!index) {
					index = createPiForeignSessionIndex();
					foreignIndexes.set(key, index);
				}
				active.foreignEvidence = piForeignEvidence(
					ctx.sessionManager,
					event.messages,
					index,
				);
			}
			// Share at most 2,000 ms of synchronous waiting for later turn writes,
			// including autocommit statements. Initial session-meta admission uses
			// the separate yielding writer budget shared with OpenCode.
			// Do not rerun the handler: it may already have committed earlier writes.
			// The outcome deadline covers the whole pass, including the foreground
			// reservation that withSqliteTransformPass may wait on before the handler
			// starts and any await the handler leaves unguarded. Work still running
			// at the deadline is abandoned by the refusal below, so its guards stop
			// further writes.
			const result = await budget.waitMandatory(
				Promise.resolve(
					// Native busy handlers cannot yield to the outcome timer. Leave
					// recovery its existing reserve even for reads and final COMMIT.
					withSqliteTurnDeadline(
						() =>
							Math.max(
								0,
								budget.remainingOutcome() -
									PI_CONTEXT_BUDGET.completionReserveMs,
							),
						() => withSqliteTransformPass(() => handler(event, ctx, budget)),
					),
				),
			);
			if (result?.messages) {
				const prepared = preparePiDispatch(
					result.messages,
					fenceEnabled ? ctx.model : undefined,
					fenceEnabled,
					ctx.cwd,
					ompVersion,
					fenceEnabled && !budget.sideTurn,
				);
				if (prepared.messages !== result.messages)
					result.messages = prepared.messages;
				// Both of these read at most eight messages, and need them as the
				// request carries them.
				const glyphs =
					fenceEnabled && piOmpEncodesGlyphs(ctx.model, ompVersion);
				const managed = result.messages.slice(0, 8);
				const head = glyphs ? piGlyphEncodedMessages(managed) : managed;
				active.managedSignature = piManagedSignature(
					piWithoutMarkupSpaces(head),
				);
				if (ctx.model?.api === "cursor-agent") {
					const cwd = glyphs ? piEncodeGlyphText(ctx.cwd) : ctx.cwd;
					// The host breaks no tags for Cursor, so the texts are hashed as
					// they are.
					const signature = piManagedSignature(head);
					// The hash of a text does not tell whether the host's notice about
					// rewritten icons stands behind it, so either form is expected.
					active.cursorRoots = [
						...new Set([
							head,
							glyphs
								? piWithGlyphNotice(head, PI_OMP_GLYPH_NOTICE, ompVersion)
								: head,
						]),
					].flatMap((messages) =>
						piCursorManagedRoots(
							messages,
							signature,
							cwd,
							ompVersion,
							glyphs ? PI_OMP_GLYPH_NOTICE : undefined,
						),
					);
				}
				active.preparedStructure = prepared.structure;
				if (active.foreignEvidence)
					piProtectPreparedRows(
						active.foreignEvidence,
						result.messages,
						prepared.structure,
					);
				active.nativeDrops = prepared.nativeDrops;
				active.harmRows = prepared.harmRows;
				if (
					fenceEnabled &&
					!budget.sideTurn &&
					piChainCapableApi(ctx.model?.api)
				)
					active.preparedHistory = piPreparedHistory(
						result.messages,
						ctx.model,
						ompVersion,
					);
				budget.completed = true;
				active.ready = true;
				// Oh My Pi persists the new prompt concurrently with preparation; its
				// message entry may not exist when the context hook first enters.
				if (inputs) active.inputBranch = inputBranch(ctx, inputs);
			}
			// Without a result Pi sends its own messages.
			if (servedSessionId)
				finishPiServedRequest(
					servedSessionId,
					ctx,
					result?.messages ?? event.messages,
					() => options.compactionOff?.(ctx) === true,
				);
			return result;
		} catch (error) {
			// Nothing this pass prepared reaches the provider.
			if (servedSessionId) countServedRefusal(servedSessionId);
			if (budget.isCancelled(error)) {
				budget.cancel();
				if (isOwned()) active.ready = false;
				return;
			}
			// A newer pass owns this session now. Calling its session-wide abort
			// API from the abandoned hook would cancel the replacement turn.
			if (error instanceof PiContextSupersededError || !isCurrent()) {
				if (
					fenceEnabled &&
					!budget.sideTurn &&
					!sideSessions.get(key)?.sides &&
					!options.compactionOff?.(ctx)
				) {
					const nonce = crypto.randomUUID();
					let nonces = unsendableNonces.get(key);
					if (!nonces) {
						nonces = new Set();
						unsendableNonces.set(key, nonces);
					}
					nonces.add(nonce);
					if (nonces.size > MAX_UNSENDABLE_NONCES_PER_SESSION) {
						const oldest = nonces.values().next().value;
						if (oldest !== undefined) nonces.delete(oldest);
					}
					event.messages.push({
						role: "user",
						content: [
							{
								type: "text",
								text: `Magic Context did not prepare this request for the current turn. ${nonce}`,
							},
						],
						timestamp: Date.now(),
					});
				}
				log(
					`[magic-context][pi] DISCARDED CONTEXT RESULT ${budget.diagnostic()}`,
					error,
				);
				throw error;
			}
			log("[magic-context][pi] turn refused", error);
			// Direct handler fixtures lack the host abort API; retain their original
			// exception contract. Real Pi contexts always supply abort().
			if (typeof ctx.abort !== "function") {
				budget.abandoned = true;
				options.onRefusal?.(
					ctx,
					budget,
					error instanceof Error ? error.message : String(error),
					isOwned,
				);
				throw error;
			}
			active.refused = true;
			active.refusalMessage = refuse(ctx, budget, error, isOwned);
			return { messages: event.messages };
		} finally {
			// Side turns have no dispatch receipt. Native Pi has no dispatch
			// fence; only OMP's live main operation needs these payload snapshots.
			if (!fenceEnabled || budget.sideTurn) releasePiOperationPayloads(active);
		}
	});
}
