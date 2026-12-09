import {
	calibrationForModelKey,
	type DecisionCalibration,
	providerMass,
} from "@magic-context/core/hooks/magic-context/decision-calibration";
import { UNKNOWN_FIT_RATIO } from "@magic-context/core/hooks/magic-context/tokenizer-calibration";
import { resolveUnknownUsageFromWireEstimate } from "@magic-context/core/hooks/magic-context/transform-context-state";
import {
	estimatePiOutgoingInputTokens,
	type PiFitEnvelope,
} from "./pi-raw-fallback";
import { piMessagesWithWireImages } from "./strip-processed-images-pi";
import { PI_IMAGE_TOKENS, tokenizePiMessages } from "./tokenize-pi-messages";

export function piRecoveryFitCalibration(calibration: DecisionCalibration): {
	toolsRatio: number;
	proseRatio: number;
} {
	return calibration.seeded
		? calibration
		: { toolsRatio: UNKNOWN_FIT_RATIO, proseRatio: UNKNOWN_FIT_RATIO };
}

/**
 * After a provider rejects a request, its cause may be a body-size limit.
 * Keep the recovery planner's serialized image credit so dropping an image
 * can make room in that body. This credit is not an admission count.
 */
export function piRecoveryToolImageTokens(
	messages: readonly unknown[],
	observeImage?: PiToolImageCreditObserver,
): Map<string, number> {
	return piToolResultImageTokens(messages, true, observeImage);
}

/** Image token cost by tool call id against a successful provider reading. */
export function piToolImageCostTokens(
	messages: readonly unknown[],
	observeImage?: PiToolImageCreditObserver,
): Map<string, number> {
	return piToolResultImageTokens(messages, false, observeImage);
}

// The recovery tokenizer used about 0.70 tokens per Base64 character on
// PNG, JPEG and WebP samples. Base64 is ASCII; 50 characters cover the small
// Pi JSON envelope (type, data and MIME type). Neither value prices admission.
const RECOVERY_TOKENS_PER_BASE64_CHARACTER = 0.7;
function piRecoveryImageCredit(dataLength: number): number {
	return Math.round((dataLength + 50) * RECOVERY_TOKENS_PER_BASE64_CHARACTER);
}

type PiToolImageCreditObserver = (
	messageIndex: number,
	partIndex: number,
	callId: string,
	tokens: number,
	bytes: number,
) => void;

/**
 * A reused call id makes it unclear which result these images belong to.
 */
function piToolResultImageTokens(
	messages: readonly unknown[],
	recovery: boolean,
	observeImage: PiToolImageCreditObserver | undefined,
): Map<string, number> {
	const counts = new Map<string, number>();
	const seen = new Set<string>();
	for (let messageIndex = 0; messageIndex < messages.length; messageIndex++) {
		const value = messages[messageIndex];
		const message = value as {
			role?: string;
			toolCallId?: string;
			content?: unknown;
		} | null;
		if (
			message?.role !== "toolResult" ||
			!message.toolCallId ||
			!Array.isArray(message.content)
		)
			continue;
		if (seen.has(message.toolCallId)) {
			counts.delete(message.toolCallId);
			continue;
		}
		seen.add(message.toolCallId);
		for (let partIndex = 0; partIndex < message.content.length; partIndex++) {
			const part = message.content[partIndex];
			if (part?.type !== "image") continue;
			const bytes =
				(recovery || observeImage) && typeof part.data === "string"
					? part.data.length
					: 0;
			const tokens = recovery ? piRecoveryImageCredit(bytes) : PI_IMAGE_TOKENS;
			counts.set(
				message.toolCallId,
				(counts.get(message.toolCallId) ?? 0) + tokens,
			);
			observeImage?.(
				messageIndex,
				partIndex,
				message.toolCallId,
				tokens,
				bytes,
			);
		}
	}
	return counts;
}

/** Count the request against a token window: the tokenizer prices each image
 * at its visual token cost, irrespective of how many bytes transport it.
 * `fitEnvelope: false` counts with calibrated ratios only (an unseeded model
 * counts neutrally), the way OpenCode counts a served request; the default
 * applies the fit envelope's margin for unseeded models. */
export function countPiOverflowRecoveryInput(
	servedMessages: readonly unknown[],
	envelope: PiFitEnvelope | undefined,
	options: { fitEnvelope?: boolean } = {},
): { tokens: number; imageParts: number } | undefined {
	return measurePiOverflowRecoveryInput(servedMessages, envelope, {
		fitEnvelope: options.fitEnvelope ?? true,
		includeReclaim: false,
	});
}

function measurePiOverflowRecoveryInput(
	servedMessages: readonly unknown[],
	envelope: PiFitEnvelope | undefined,
	options: { fitEnvelope: boolean; includeReclaim: boolean },
):
	| { tokens: number; imageParts: number; reclaimInputTokens: number }
	| undefined {
	if (!envelope || !estimatePiOutgoingInputTokens([], envelope).trusted) return;
	// Images the model cannot take go out as a short note.
	const messages = piMessagesWithWireImages(servedMessages, {
		modelAcceptsImages: envelope.modelAcceptsImages !== false,
	});
	let imageParts = 0;
	let reclaimToolDelta = 0;
	let reclaimProseDelta = 0;
	for (const value of messages) {
		if (!value || typeof value !== "object") return;
		const message = value as { role?: string; content?: unknown };
		if (message.role === "system") {
			// The host envelope already counts the effective prompt and tool deltas.
			// Validate protocol rows without charging their content a second time.
			if (typeof message.content === "string") continue;
			if (
				!Array.isArray(message.content) ||
				!message.content.every(
					(part) => part?.type === "text" && typeof part.text === "string",
				)
			)
				return;
			continue;
		}
		if (
			!["user", "assistant", "toolResult", "custom"].includes(
				message.role ?? "",
			)
		)
			return;
		if (typeof message.content === "string") continue;
		if (!Array.isArray(message.content)) return;
		for (const value of message.content) {
			if (!value || typeof value !== "object") return;
			const part = value as { type?: string; data?: string };
			if (part.type === "image") {
				if (typeof part.data !== "string") return;
				imageParts++;
				if (options.includeReclaim) {
					const delta =
						piRecoveryImageCredit(part.data.length) - PI_IMAGE_TOKENS;
					if (message.role === "toolResult") reclaimToolDelta += delta;
					else reclaimProseDelta += delta;
				}
			} else if (
				!["text", "thinking", "redacted_thinking", "toolCall"].includes(
					part.type ?? "",
				)
			)
				return;
		}
	}
	const raw = tokenizePiMessages([...messages]);
	const calibration =
		envelope.calibration ?? calibrationForModelKey(envelope.modelKey);
	const mass = {
		system: envelope.systemTokens,
		tools: envelope.toolDefinitionTokens + raw.toolCall,
		prose: raw.conversation,
	};
	const tokens = providerMass(mass, calibration, options.fitEnvelope);
	return {
		tokens,
		imageParts,
		reclaimInputTokens: options.includeReclaim
			? providerMass(
					{
						...mass,
						tools: mass.tools + reclaimToolDelta,
						prose: mass.prose + reclaimProseDelta,
					},
					calibration,
					options.fitEnvelope,
				)
			: tokens,
	};
}

/** Size a refused draft for reclaim only, including its serialized image mass. */
export function estimatePiOverflowReclaimInputTokens(
	servedMessages: readonly unknown[],
	envelope: PiFitEnvelope | undefined,
	options?: { fitEnvelope?: boolean },
): number | undefined {
	return measurePiOverflowRecoveryInput(servedMessages, envelope, {
		fitEnvelope: options?.fitEnvelope ?? true,
		includeReclaim: true,
	})?.reclaimInputTokens;
}

export function resolvePiOverflowRecoveryUsage(args: {
	usage: { inputTokens: number; percentage: number };
	pricedPass: boolean;
	providerOverflow: boolean;
	messages: readonly unknown[];
	envelope: PiFitEnvelope | undefined;
	usableHardLimit: number | undefined;
}): { inputTokens: number; percentage: number; fitInputTokens?: number } {
	if (!args.pricedPass || !args.providerOverflow || args.usage.inputTokens > 0)
		return args.usage;
	const measured = measurePiOverflowRecoveryInput(
		args.messages,
		args.envelope,
		{
			fitEnvelope: true,
			includeReclaim: true,
		},
	);
	if (!measured) return args.usage;
	const reclaimUsage = resolveUnknownUsageFromWireEstimate({
		usage: args.usage,
		pricedPass: args.pricedPass,
		wireEstimateTokens: measured.reclaimInputTokens,
		windowTokens: args.usableHardLimit,
	});
	// This separate count is only evidence that the retry can be measured.
	// The pipeline still uses the original reclaim reading and percentage.
	return { ...reclaimUsage, fitInputTokens: measured.tokens };
}
