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
 * Image token cost of each tool result, by tool call id. Use the same price as
 * the whole-request estimate so the planner does not count image data as text.
 */
export function piToolImageCostTokens(
	messages: readonly unknown[],
): Map<string, number> {
	const counts = new Map<string, number>();
	const seen = new Set<string>();
	for (const value of messages) {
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
			// A reused call id makes it unclear which tool-result images this count belongs to.
			counts.delete(message.toolCallId);
			continue;
		}
		seen.add(message.toolCallId);
		for (const part of message.content) {
			if (part?.type === "image")
				counts.set(
					message.toolCallId,
					(counts.get(message.toolCallId) ?? 0) + PI_IMAGE_TOKENS,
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
	if (!envelope || !estimatePiOutgoingInputTokens([], envelope).trusted) return;
	// Images the model cannot take go out as a short note.
	const messages = piMessagesWithWireImages(servedMessages, {
		modelAcceptsImages: envelope.modelAcceptsImages !== false,
	});
	let imageParts = 0;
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
			} else if (
				!["text", "thinking", "redacted_thinking", "toolCall"].includes(
					part.type ?? "",
				)
			)
				return;
		}
	}
	const raw = tokenizePiMessages([...messages]);
	return {
		tokens: providerMass(
			{
				system: envelope.systemTokens,
				tools: envelope.toolDefinitionTokens + raw.toolCall,
				prose: raw.conversation,
			},
			envelope.calibration ?? calibrationForModelKey(envelope.modelKey),
			options.fitEnvelope ?? true,
		),
		imageParts,
	};
}

export function estimatePiOverflowRecoveryInputTokens(
	servedMessages: readonly unknown[],
	envelope: PiFitEnvelope | undefined,
	options?: { fitEnvelope?: boolean },
): number | undefined {
	return countPiOverflowRecoveryInput(servedMessages, envelope, options)
		?.tokens;
}

export function resolvePiOverflowRecoveryUsage(args: {
	usage: { inputTokens: number; percentage: number };
	pricedPass: boolean;
	providerOverflow: boolean;
	messages: readonly unknown[];
	envelope: PiFitEnvelope | undefined;
	usableHardLimit: number | undefined;
}): { inputTokens: number; percentage: number } {
	if (!args.pricedPass || !args.providerOverflow || args.usage.inputTokens > 0)
		return args.usage;
	return resolveUnknownUsageFromWireEstimate({
		usage: args.usage,
		pricedPass: args.pricedPass,
		wireEstimateTokens: estimatePiOverflowRecoveryInputTokens(
			args.messages,
			args.envelope,
		),
		windowTokens: args.usableHardLimit,
	});
}
