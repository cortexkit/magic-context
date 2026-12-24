import type { PiChatHistoryModel } from "./pi-dispatch-chat-history";
import { ompVersionBefore } from "./pi-harness-kind";

/*
 * Audio and video in a tool result. The OpenAI formats allow neither there, so
 * Oh My Pi sends them in a user message of its own behind the last result of the
 * run. They reach a tool result when the host folds a message into it (see
 * pi-dispatch-omp-fold.ts) or when a tool returns them.
 */

function object(value: unknown): Record<string, unknown> | undefined {
	return value && typeof value === "object" && !Array.isArray(value)
		? (value as Record<string, unknown>)
		: undefined;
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

/** The Responses part for one audio block (openai-shared.ts convertResponsesInputAudio, 19.6.0 to 19.8.12). */
export function piResponsesAudio(
	block: Record<string, unknown>,
): Record<string, unknown> {
	const format = object(block.format);
	return {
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
	};
}

/**
 * Whether the model is sent a video itself instead of its preview image. The
 * host's catalogue writes the switch only for the plain Responses API.
 */
export function piReadsVideo(model: PiChatHistoryModel | undefined): boolean {
	return object(model?.compat)?.supportsVideoRead === true;
}

/** The Responses part for one video block (convertResponsesInputVideoReference). */
export function piResponsesVideo(
	block: Record<string, unknown>,
): Record<string, unknown> {
	return {
		type: "input_video_reference",
		execution: "client",
		video_id: block.videoId,
	};
}

/**
 * The content parts a Responses converter moves out of one tool result, in
 * order: audio for a model that hears it, video for one that reads it. From
 * 19.6.0 (openai-shared.ts encodeResponsesToolResultOutput, 19.8.10 :3303);
 * earlier hosts know neither block.
 */
export function piResponsesToolMedia(
	source: unknown,
	model: PiChatHistoryModel | undefined,
	ompHostVersion?: string,
): unknown[] {
	if (ompVersionBefore(ompHostVersion, [19, 6, 0])) return [];
	const message = object(source);
	if (message?.role !== "toolResult" || !Array.isArray(message.content))
		return [];
	const from = message.toolName || "tool";
	const caption = (text: string) => ({ type: "input_text", text });
	return message.content.flatMap((value) => {
		const block = object(value);
		if (block?.type === "audio" && model?.input?.includes("audio"))
			return [
				caption(
					`Attached audio from ${from}${block.sourcePath ? ` (${block.sourcePath})` : ""}:`,
				),
				piResponsesAudio(block),
			];
		if (block?.type === "video" && piReadsVideo(model))
			return [
				caption(`Attached video from ${from} (video_id: ${block.videoId}):`),
				piResponsesVideo(block),
			];
		return [];
	});
}
