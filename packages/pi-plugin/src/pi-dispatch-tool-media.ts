import type { PiChatHistoryModel } from "./pi-dispatch-chat-history";
import { ompVersionBefore } from "./pi-harness-kind";

/*
 * Audio in a tool result. The OpenAI formats allow no audio there, so Oh My Pi
 * sends it in a user message of its own behind the last result of the run. Audio
 * reaches a tool result when the host folds a message into it (see
 * pi-dispatch-omp-fold.ts) or when a tool returns it.
 */

function object(value: unknown): Record<string, unknown> | undefined {
	return value && typeof value === "object" && !Array.isArray(value)
		? (value as Record<string, unknown>)
		: undefined;
}

function audioBlocks(
	message: Record<string, unknown> | undefined,
	model: PiChatHistoryModel | undefined,
): Record<string, unknown>[] {
	if (
		!model?.input?.includes("audio") ||
		message?.role !== "toolResult" ||
		!Array.isArray(message.content)
	)
		return [];
	return message.content.flatMap((value) => {
		const block = object(value);
		return block?.type === "audio" ? [block] : [];
	});
}

/** The content types whose audio Chat Completions can carry (convertCompletionsAudio). */
const CHAT_FORMATS: Record<string, string> = {
	"audio/wav": "wav",
	"audio/x-wav": "wav",
	"audio/wave": "wav",
	"audio/mpeg": "mp3",
	"audio/mp3": "mp3",
};

/**
 * The Chat Completions part for one audio block of a tool result, or undefined
 * when the host sends none. @oh-my-pi/pi-ai providers/openai-completions.ts
 * convertMessages, 19.8.10 :3214-3300; 19.7.1 and earlier leave audio out of
 * tool results.
 */
export function piChatToolAudio(
	block: Record<string, unknown>,
	model: PiChatHistoryModel,
	ompHostVersion?: string,
): unknown {
	const format = CHAT_FORMATS[String(block.mimeType).toLowerCase()];
	return format &&
		model.input?.includes("audio") &&
		!ompVersionBefore(ompHostVersion, [19, 8, 0])
		? { type: "input_audio", input_audio: { data: block.data, format } }
		: undefined;
}

/**
 * The content parts a Responses converter moves out of one tool result, in
 * order. From 19.6.0 (openai-shared.ts encodeResponsesToolResultOutput, 19.8.10
 * :3303); earlier hosts know no audio blocks.
 */
export function piResponsesToolAudio(
	source: unknown,
	model: PiChatHistoryModel | undefined,
	ompHostVersion?: string,
): unknown[] {
	if (ompVersionBefore(ompHostVersion, [19, 6, 0])) return [];
	const message = object(source);
	return audioBlocks(message, model).flatMap((block) => {
		const format = object(block.format);
		return [
			{
				type: "input_text",
				text: `Attached audio from ${message?.toolName || "tool"}${block.sourcePath ? ` (${block.sourcePath})` : ""}:`,
			},
			{
				type: "input_audio",
				audio_url: `data:${block.mimeType};base64,${block.data}`,
				...(format
					? {
							format:
								format.type === "audio/pcm"
									? {
											type: "audio/pcm",
											sample_rate: format.sampleRate ?? 16_000,
										}
									: { type: format.type },
						}
					: {}),
			},
		];
	});
}
