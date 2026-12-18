import {
	calibrationForModelKey,
	type DecisionCalibration,
	hasMeasuredDecisionCalibration,
	providerMass,
} from "@magic-context/core/hooks/magic-context/decision-calibration";
import { describeDegradedPassFailure } from "@magic-context/core/hooks/magic-context/degraded-pass-refusal";
import {
	hasTokenizerForFit,
	tokenCountUsesByteBound,
} from "@magic-context/core/hooks/magic-context/read-session-formatting";
import { UNKNOWN_FIT_RATIO } from "@magic-context/core/hooks/magic-context/tokenizer-calibration";
import { isTransientSqliteError } from "@magic-context/core/shared/sqlite";
import { isTransientPiStorageError } from "./pi-lkg";
import { piMessagesWithWireImages } from "./strip-processed-images-pi";
import {
	PI_IMAGE_TOKENS,
	type PiMessageTokenCounts,
	piFitMessageBytesPricingImages,
	type TokenizePiMessagesOptions,
	tokenizePiMessages,
} from "./tokenize-pi-messages";

export class PiStorageBusyError extends Error {
	readonly code = "PI_STORAGE_BUSY";
	readonly recoverable = true;

	constructor(options?: { cause?: unknown }) {
		super("Magic Context storage is busy; send your message again", options);
		this.name = "PiStorageBusyError";
	}
}

/**
 * A stage the served messages depend on failed (tagging, or the replay of the
 * session's persisted drops), so Pi's own messages would go out without the
 * session's reductions. The context handler treats it like a transient storage
 * failure: replay the last good request if it fits, otherwise refuse the turn.
 */
export class PiDegradedPassError extends Error {
	readonly code = "PI_DEGRADED_PASS";
	readonly recoverable = true;

	constructor(
		readonly site: string,
		/** `message` replaces the generic wording when the cause has its own refusal text. */
		options?: { cause?: unknown; message?: string },
	) {
		super(
			options?.message ?? describeDegradedPassFailure(site, options?.cause),
			options,
		);
		this.name = "PiDegradedPassError";
	}
}

export function piFallbackRefusal(site: string, cause: unknown): Error {
	const seen = new Set<unknown>();
	let current = cause;
	while (current && typeof current === "object" && !seen.has(current)) {
		seen.add(current);
		if (
			current instanceof PiStorageBusyError ||
			isTransientSqliteError(current) ||
			isTransientPiStorageError(current)
		)
			return new PiStorageBusyError({ cause });
		current = (current as { cause?: unknown }).cause;
	}
	return cause instanceof PiDegradedPassError
		? cause
		: new PiDegradedPassError(site, { cause });
}

/**
 * Last-resort size guard for Pi's unmodified messages after an ordinary
 * handler failure. True only when the messages alone, without the system
 * prompt and tool definitions, already exceed the limit; a request that is
 * shown to be over it would only be rejected by the provider. Messages that
 * cannot be read or counted are not shown to be over the limit.
 */
export function piRawMessagesExceedLimit(
	messages: readonly unknown[],
	contextLimit: number | undefined,
): { exceeds: boolean; tokens: number | null } {
	if (!contextLimit || !Number.isFinite(contextLimit) || contextLimit <= 0) {
		return { exceeds: false, tokens: null };
	}
	try {
		const raw = tokenizePiMessages([...messages]);
		const tokens = raw.conversation + raw.toolCall;
		return {
			exceeds: Number.isFinite(tokens) && tokens > contextLimit,
			tokens,
		};
	} catch {
		return { exceeds: false, tokens: null };
	}
}

export interface PiFitEnvelope {
	modelKey: string;
	systemTokens: number;
	toolDefinitionTokens: number;
	/** Token count for definitions active on this route, not all registered tools. */
	refusalToolDefinitionTokens?: number;
	toolDefinitionsMeasured?: boolean;
	/** Serialized system-and-tool envelope before conversation messages are added. */
	envelopeBytes?: number;
	/** Identity of the system prompt and tool definitions used for this route. */
	envelopeSignature?: string;
	/** Session's saved fit policy; without one, use the unknown-model rule. */
	calibration?: DecisionCalibration;
	/**
	 * False when the session's model declares no image input, so the host sends
	 * a short note instead of each image. Missing means images are sent.
	 */
	modelAcceptsImages?: boolean;
}

/** The messages with their images as the request carries them (piMessagesWithWireImages). */
function piSentMessages(
	messages: readonly unknown[],
	observed: PiFitEnvelope | undefined,
): readonly unknown[] {
	return piMessagesWithWireImages(messages, {
		modelAcceptsImages: observed?.modelAcceptsImages !== false,
	});
}

/** A measured prefix whose appended messages carry their images as the request does. */
function piSentMeasuredPrefix(
	measuredPrefix: PiMeasuredPrefixFit | undefined,
	observed: PiFitEnvelope | undefined,
): PiMeasuredPrefixFit | undefined {
	if (!measuredPrefix || observed?.modelAcceptsImages !== false)
		return measuredPrefix;
	return {
		...measuredPrefix,
		appendedMessages: piSentMessages(measuredPrefix.appendedMessages, observed),
	};
}

/** Price tokenizer counts in provider units for both pressure and admission. */
export function pricePiTokenCounts(
	counts: PiMessageTokenCounts,
	calibration: DecisionCalibration,
	envelope?: Pick<PiFitEnvelope, "systemTokens" | "toolDefinitionTokens">,
	fit = false,
): number {
	return providerMass(
		{
			system: envelope?.systemTokens ?? 0,
			tools: (envelope?.toolDefinitionTokens ?? 0) + counts.toolCall,
			prose: counts.conversation,
		},
		calibration,
		fit,
	);
}

/** Require current system/tool counts for an estimate. Missing metadata alone
 * must not reject a request. Images are priced as the request carries them. */
export function estimatePiOutgoingInputTokens(
	servedMessages: readonly unknown[],
	observed?: PiFitEnvelope,
	servedMeasuredPrefix?: PiMeasuredPrefixFit,
	contextLimit?: number,
	/**
	 * The pass's per-message token cache. Every cached count is checked against
	 * the message's exact token-relevant fields, so the estimate is the same
	 * number it would compute alone, without re-tokenizing unchanged history.
	 */
	tokenCounts?: Pick<TokenizePiMessagesOptions, "cache" | "stableId">,
): {
	tokens: number;
	trusted: boolean;
	refusalGrade?: boolean;
	refusalTokens?: number;
	refusalBasis?: "calibrated" | "provider-prefix" | "byte-bound";
} {
	if (
		!observed ||
		!Number.isFinite(observed.systemTokens) ||
		observed.systemTokens <= 0 ||
		!Number.isFinite(observed.toolDefinitionTokens) ||
		observed.toolDefinitionTokens < 0 ||
		!hasTokenizerForFit()
	)
		return { tokens: 0, trusted: false };
	const messages = piSentMessages(servedMessages, observed);
	const measuredPrefix = piSentMeasuredPrefix(servedMeasuredPrefix, observed);
	const knownRole = (message: unknown) => {
		if (!message || typeof message !== "object") return false;
		return ["user", "assistant", "toolResult", "custom"].includes(
			(message as { role?: string }).role ?? "",
		);
	};
	const countable = (message: unknown) => {
		if (!knownRole(message)) return false;
		const m = message as { role?: string; content?: unknown };
		return (
			typeof m.content === "string" ||
			(Array.isArray(m.content) &&
				m.content.every(
					(p) =>
						p &&
						typeof p === "object" &&
						[
							"text",
							"thinking",
							"redacted_thinking",
							"toolCall",
							"image",
						].includes(String(p.type)),
				))
		);
	};
	const complete = messages.every(countable);
	// An image is priced at a fixed per-image cost (PI_IMAGE_TOKENS), an
	// estimate that a small image can come in under. It can ask for reclaim but
	// is no proven minimum, so a request with images never yields refusal-grade
	// evidence from this count.
	const hasImages = messages.some((message) => {
		const content = (message as { content?: unknown } | null)?.content;
		return (
			Array.isArray(content) &&
			content.some(
				(part) => part && typeof part === "object" && part.type === "image",
			)
		);
	});
	const measuredForBounds =
		measuredPrefix &&
		measuredPrefix.modelKey === observed.modelKey &&
		observed.envelopeSignature &&
		measuredPrefix.envelopeSignature === observed.envelopeSignature &&
		Number.isSafeInteger(measuredPrefix.inputTokens) &&
		measuredPrefix.inputTokens > 0
			? measuredPrefix
			: undefined;
	if (contextLimit && Number.isFinite(contextLimit) && contextLimit > 0) {
		const priced = measuredForBounds?.appendedMessages ?? messages;
		const baseline = measuredForBounds?.inputTokens ?? 0;
		let contentBytes = 0;
		for (const rawMessage of priced.filter(knownRole)) {
			const message = rawMessage as {
				content:
					| string
					| Array<{
							type?: string;
							text?: string;
							thinking?: string;
							redacted?: boolean;
							thinkingSignature?: string;
							textSignature?: string;
							name?: string;
							arguments?: unknown;
					  }>;
			};
			if (typeof message.content === "string")
				contentBytes += Buffer.byteLength(message.content);
			else if (Array.isArray(message.content))
				for (const part of message.content) {
					if (!part || typeof part !== "object") continue;
					// Count known provider text even beside an image or extension part.
					// Unsupported parts may add input, but cannot subtract that text.
					for (const value of [
						part.type === "text" ? part.text : undefined,
						part.type === "thinking" && !part.redacted
							? part.thinking
							: undefined,
						part.type === "toolCall" ? part.name : undefined,
					])
						if (typeof value === "string")
							contentBytes += Buffer.byteLength(value);
					if (part.type === "toolCall" && part.arguments !== undefined)
						contentBytes += Buffer.byteLength(JSON.stringify(part.arguments));
				}
			if (baseline + Math.ceil(contentBytes / 4) > contextLimit) break;
		}
		const lower = baseline + Math.ceil(contentBytes / 4);
		if (lower > contextLimit)
			return {
				tokens: lower,
				trusted: false,
				refusalGrade: true,
				refusalTokens: lower,
				refusalBasis: "byte-bound",
			};
		const envelope = measuredForBounds
			? baseline
			: providerMass(
					{
						system: observed.systemTokens,
						tools: observed.toolDefinitionTokens,
					},
					observed.calibration ?? calibrationForModelKey(observed.modelKey),
					true,
				);
		const fit =
			observed.calibration ?? calibrationForModelKey(observed.modelKey);
		const upper =
			envelope +
			Math.max(UNKNOWN_FIT_RATIO, fit.toolsRatio, fit.proseRatio) *
				priced.reduce<number>(
					(sum, message) => sum + piFitMessageBytesPricingImages(message),
					0,
				);
		if (upper <= contextLimit)
			return {
				tokens: upper,
				trusted: true,
				refusalGrade: false,
				refusalBasis: "byte-bound",
			};
	}
	if (!complete) {
		// Unrecognized extension roles/parts require counting their entire JSON,
		// including metadata the provider might omit. That estimate can request
		// reclaim, but cannot prove that the actual request exceeds the window.
		return {
			tokens: providerMass(
				{
					system: observed.systemTokens,
					tools:
						observed.toolDefinitionTokens +
						messages.reduce<number>(
							(sum, message) => sum + piFitMessageBytesPricingImages(message),
							0,
						),
				},
				observed.calibration ?? calibrationForModelKey(observed.modelKey),
				true,
			),
			trusted: true,
			refusalGrade: false,
		};
	}
	const bounded = messages.some((rawMessage) => {
		const content = (rawMessage as { content: unknown }).content;
		if (typeof content === "string") return tokenCountUsesByteBound(content);
		return (content as Array<Record<string, unknown>>).some((part) =>
			[
				part.text,
				part.redacted ? undefined : part.thinking,
				part.name,
				part.arguments === undefined
					? undefined
					: JSON.stringify(part.arguments),
			].some(
				(value) => typeof value === "string" && tokenCountUsesByteBound(value),
			),
		);
	});
	if (bounded)
		return {
			tokens: providerMass(
				{
					system: observed.systemTokens,
					tools:
						observed.toolDefinitionTokens +
						messages.reduce<number>(
							(sum, message) => sum + piFitMessageBytesPricingImages(message),
							0,
						),
				},
				observed.calibration ?? calibrationForModelKey(observed.modelKey),
				true,
			),
			trusted: true,
			refusalGrade: false,
			refusalBasis: "byte-bound",
		};
	const raw = tokenizePiMessages(
		[...messages],
		tokenCounts ? { ...tokenCounts, prune: false } : undefined,
	);
	const calibration =
		observed.calibration ?? calibrationForModelKey(observed.modelKey);
	// Admission (deciding whether to send) uses the session's saved fit policy.
	// Refusal-grade evidence must instead use this route's measured model seed,
	// never the unknown-model fit multiplier.
	const refusalCalibration = calibrationForModelKey(observed.modelKey);
	const tokens = pricePiTokenCounts(raw, calibration, observed, true);
	const refusalGrade =
		Number.isFinite(tokens) &&
		!hasImages &&
		messages.every((rawMessage) => {
			const content = (rawMessage as { content: unknown }).content;
			if (typeof content === "string") return !tokenCountUsesByteBound(content);
			return (content as Array<Record<string, unknown>>).every((part) =>
				[
					part.text,
					part.redacted ? undefined : part.thinking,
					part.name,
					part.arguments === undefined
						? undefined
						: JSON.stringify(part.arguments),
				].every(
					(value) =>
						typeof value !== "string" || !tokenCountUsesByteBound(value),
				),
			);
		}) &&
		hasMeasuredDecisionCalibration(refusalCalibration) &&
		observed.toolDefinitionsMeasured === true &&
		Number.isFinite(observed.refusalToolDefinitionTokens) &&
		observed.refusalToolDefinitionTokens! >= 0;
	const measured =
		measuredPrefix &&
		measuredPrefix.modelKey === observed.modelKey &&
		observed.envelopeSignature &&
		measuredPrefix.envelopeSignature === observed.envelopeSignature &&
		Number.isSafeInteger(measuredPrefix.inputTokens) &&
		measuredPrefix.inputTokens > 0
			? measuredPrefix
			: undefined;
	const tail = measured
		? tokenizePiMessages([...measured.appendedMessages])
		: raw;
	const refusalTokens = refusalGrade
		? (measured?.inputTokens ?? 0) +
			providerMass(
				{
					system: measured ? 0 : observed.systemTokens,
					tools:
						(measured ? 0 : observed.refusalToolDefinitionTokens!) +
						tail.toolCall,
					prose: tail.conversation,
				},
				refusalCalibration,
			)
		: undefined;
	return {
		tokens,
		trusted: Number.isFinite(tokens),
		refusalGrade,
		refusalTokens,
		refusalBasis: refusalGrade
			? measured
				? "provider-prefix"
				: "calibrated"
			: undefined,
	};
}

export interface PiMeasuredPrefixFit {
	modelKey: string;
	envelopeSignature: string;
	inputTokens: number;
	appendedMessages: readonly unknown[];
	/** Messages sent in the previous request, used only to measure estimate drift. */
	previousMessages?: readonly unknown[];
}

/** Prefer correlated provider input plus the new tail; otherwise price the full envelope. */
export function assertPiRawFallbackFits(
	servedMessages: readonly unknown[],
	contextLimit: number | undefined,
	log: (message: string) => void,
	cause: unknown,
	observed?: PiFitEnvelope,
	servedMeasuredPrefix?: PiMeasuredPrefixFit,
	onRefusal?: (reason: string) => void,
): void {
	const messages = piSentMessages(servedMessages, observed);
	const measuredPrefix = piSentMeasuredPrefix(servedMeasuredPrefix, observed);
	if (
		!contextLimit ||
		!Number.isFinite(contextLimit) ||
		!observed ||
		!Number.isFinite(observed.systemTokens) ||
		observed.systemTokens <= 0 ||
		!Number.isFinite(observed.toolDefinitionTokens) ||
		observed.toolDefinitionTokens < 0 ||
		(observed.envelopeBytes !== undefined &&
			(!Number.isFinite(observed.envelopeBytes) || observed.envelopeBytes < 0))
	) {
		onRefusal?.("request sizes are incomplete");
		log("raw_fallback_refused completeness=partial");
		throw piFallbackRefusal("fallback-metadata-incomplete", cause);
	}
	const measured =
		measuredPrefix &&
		measuredPrefix.modelKey === observed.modelKey &&
		observed.envelopeSignature &&
		measuredPrefix.envelopeSignature === observed.envelopeSignature &&
		Number.isSafeInteger(measuredPrefix.inputTokens) &&
		measuredPrefix.inputTokens > 0
			? measuredPrefix
			: undefined;
	const baseInputTokens = measured?.inputTokens ?? 0;
	const pricedMessages = measured?.appendedMessages ?? messages;
	log(
		`lkg_fit_basis=${measured ? "provider_input" : "host_metadata"} measured_input=${baseInputTokens}`,
	);
	// Explicit count-only callers use a conservative proxy for their measured
	// envelope. The installed handler supplies the actual serialized host metadata.
	// The proxy reads four bytes per token, so each image counts as
	// 4 × PI_IMAGE_TOKENS bytes: the same per-image price the outgoing estimate
	// and the token count below use, not its base64 payload.
	let bytes = measured
		? 1
		: 1 +
			(observed.envelopeBytes ??
				20 + 4 * (observed.systemTokens + observed.toolDefinitionTokens));
	let serializationFailed = false;
	try {
		for (const message of pricedMessages) {
			bytes += piFitMessageBytesPricingImages(message, 4 * PI_IMAGE_TOKENS) + 1;
			if (baseInputTokens + Math.ceil(bytes / 4) > contextLimit) break;
		}
	} catch {
		serializationFailed = true;
	}
	const proxyTokens = baseInputTokens + Math.ceil(bytes / 4);
	if (serializationFailed || proxyTokens > contextLimit) {
		onRefusal?.(
			serializationFailed
				? "request could not be serialized"
				: "request exceeds the context window",
		);
		log(
			`raw_fallback_over_context_limit proxy_bytes=${bytes} proxy_tokens=${proxyTokens} limit=${contextLimit} early_abort=true serialization_failed=${serializationFailed}`,
		);
		throw piFallbackRefusal(
			serializationFailed
				? "fallback-serialization-failed"
				: "fallback-over-context-limit",
			cause,
		);
	}
	// Image parts are countable: tokenizePiMessages prices each at
	// PI_IMAGE_TOKENS, as the outgoing estimate does, so both checks agree on a
	// request that carries images.
	const complete = pricedMessages.every((message) => {
		if (!message || typeof message !== "object") return false;
		const m = message as { role?: string; content?: unknown };
		return (
			["user", "assistant", "toolResult", "custom"].includes(m.role ?? "") &&
			(typeof m.content === "string" ||
				(Array.isArray(m.content) &&
					m.content.every(
						(p: unknown) =>
							p !== null &&
							typeof p === "object" &&
							[
								"text",
								"thinking",
								"redacted_thinking",
								"toolCall",
								"image",
							].includes(String((p as { type?: unknown }).type)),
					)))
		);
	});
	const raw = tokenizePiMessages([...pricedMessages]);
	if (!hasTokenizerForFit()) {
		onRefusal?.("exact tokenizer is unavailable");
		log("raw_fallback_refused completeness=partial tokenizer=unavailable");
		throw piFallbackRefusal("fallback-tokenizer-unavailable", cause);
	}
	const tokens =
		baseInputTokens +
		providerMass(
			{
				system: measured ? 0 : observed.systemTokens,
				tools: (measured ? 0 : observed.toolDefinitionTokens) + raw.toolCall,
				prose: raw.conversation,
			},
			observed.calibration ?? calibrationForModelKey(observed.modelKey),
			true,
		);
	// Name the actual reason for refusing: a message this count cannot price
	// is not a request over the limit.
	if (!complete) {
		onRefusal?.("some messages could not be counted");
		log("raw_fallback_refused completeness=partial messages=unpriceable");
		throw piFallbackRefusal("fallback-messages-incomplete", cause);
	}
	if (!Number.isFinite(tokens) || tokens <= 0) {
		onRefusal?.("request token count is unusable");
		log(`raw_fallback_refused count=unusable tokens=${tokens}`);
		throw piFallbackRefusal("fallback-over-context-limit", cause);
	}
	if (tokens > contextLimit) {
		onRefusal?.("request exceeds the context window");
		log(
			`raw_fallback_over_context_limit tokens=${Math.ceil(tokens)} limit=${contextLimit} proxy_bytes=${bytes} proxy_tokens=${proxyTokens}`,
		);
		throw piFallbackRefusal("fallback-over-context-limit", cause);
	}
}

/** Reject a request only when its proven minimum exceeds the window; an estimated excess requests reclaim. */
export function classifyPiOutgoingFit(
	estimate: ReturnType<typeof estimatePiOutgoingInputTokens>,
	limit: number | undefined,
): "over-window-proof" | "upper-estimate-pressure" | "fits-or-unknown" {
	if (!limit || !Number.isFinite(limit) || limit <= 0) return "fits-or-unknown";
	if (
		estimate.refusalGrade &&
		typeof estimate.refusalTokens === "number" &&
		Number.isFinite(estimate.refusalTokens) &&
		estimate.refusalTokens > limit
	)
		return "over-window-proof";
	return estimate.trusted &&
		Number.isFinite(estimate.tokens) &&
		estimate.tokens > limit
		? "upper-estimate-pressure"
		: "fits-or-unknown";
}
