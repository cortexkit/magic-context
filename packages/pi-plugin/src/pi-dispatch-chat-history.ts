/**
 * History-only equivalences for Oh My Pi (OMP) 18.10.4's Chat serializer.
 * Source citations below are in @oh-my-pi/pi-ai/src/providers/.
 */
import { piOmitsTruncatedAssistant } from "./pi-dispatch-assistant-history";
import { piChatWritesBridges } from "./pi-dispatch-chat-bridge";
import { piChatToolAudio } from "./pi-dispatch-tool-media";
import { piToolCallPairing } from "./pi-dispatch-tool-pairing";

export interface PiChatHistoryModel {
	api?: string;
	id?: string;
	provider?: string;
	input?: readonly string[];
	compat?: unknown;
	requiresToolResultImageHoisting?: boolean;
}

export type PiChatHistoryStep =
	| { kind: "source"; index: number }
	| { kind: "note"; text: string }
	/** The assistant row in front of a user message; see pi-dispatch-chat-bridge.ts. */
	| { kind: "bridge" }
	| {
			kind: "images";
			urls: readonly string[];
			/** Set when audio stands among the images: the whole content of the row. */
			content?: readonly unknown[];
			/** The bridges the host writes here when it drops all of these images. */
			bridgesWithoutMedia?: number;
	  };

const MAX_EXACT_UNITS = 32 * 1024 * 1024;
const IMAGE_CAPTION = "Attached image(s) from tool result:";
// openai-completions.ts convertMessages, 19.8.0 to 19.8.10 :3293.
const MEDIA_CAPTION = "Attached media from tool result:";

function object(value: unknown): Record<string, unknown> | undefined {
	return value && typeof value === "object" && !Array.isArray(value)
		? (value as Record<string, unknown>)
		: undefined;
}

/**
 * Whether the host leaves a user or developer message out because it has no
 * nonblank text and no media (audio and video a model cannot take leave a
 * note). An empty compaction summary with blocks: [] is such a message; one
 * without blocks is not, because the host puts it into a text of its own.
 */
export function piOmitsBlankUser(
	message: Record<string, unknown> | undefined,
): boolean {
	if (message?.role !== "user" && message?.role !== "developer") return false;
	const { content } = message;
	if (typeof content === "string") return !content.trim();
	return (
		Array.isArray(content) &&
		!content.some((value) => {
			const block = object(value);
			return (
				["image", "audio", "video"].includes(String(block?.type)) ||
				(block?.type === "text" &&
					typeof block.text === "string" &&
					block.text.trim())
			);
		})
	);
}

function omitsAssistant(
	message: Record<string, unknown>,
	model: PiChatHistoryModel,
	compat: Record<string, unknown>,
): boolean {
	if (!Array.isArray(message.content)) return false;
	if (piOmitsTruncatedAssistant(message)) return true;
	let thinking = false;
	for (const value of message.content) {
		const block = object(value);
		if (!block) return false;
		if (block.type === "text") {
			if (typeof block.text !== "string" || block.text.trim()) return false;
		} else if (block.type === "thinking") {
			if (typeof block.thinking !== "string") return false;
			thinking ||= block.thinking.trim().length > 0;
		} else return false;
	}
	if (compat.requiresReasoningContentForAllAssistantTurns === true)
		return false;
	if (!thinking) return true;
	// The Chat serializer drops reasoning that this model cannot replay. Reasoning
	// from a different provider/model may instead become visible assistant text;
	// keep that row unless the current model's omission is established.
	// openai-completions.ts:2470-2573,2691-2704.
	return (
		message.api === model.api &&
		message.provider === model.provider &&
		message.model === model.id &&
		compat.requiresThinkingAsText !== true &&
		compat.requiresReasoningContentForToolCalls !== true &&
		compat.replayReasoningContent !== true &&
		compat.mistralReasoningContentParts !== true &&
		compat.thinkingFormat !== "zai"
	);
}

/**
 * APIs whose requests can come from the Chat Completions converter. Oh My Pi
 * sends "openrouter" models through it when PI_OPENROUTER_RESPONSES is 0
 * (@oh-my-pi/pi-ai stream.ts, 19.8.10 :1542), else through the Responses one,
 * whose requests are not compared with this plan.
 */
export function piChatApi(api: string | undefined): boolean {
	return api === "openai-completions" || api === "openrouter";
}

/** Snapshot omitted assistants, exact orphan-result notes and positioned tool images. */
export function piChatHistoryPlan(
	messages: readonly unknown[],
	model: PiChatHistoryModel | undefined,
	ompHostVersion?: string,
): readonly PiChatHistoryStep[] | undefined {
	if (!model || !piChatApi(model.api)) return undefined;
	const compat = object(model.compat) ?? {};
	// The input is the shared host-window projection, so every result already
	// sits in its call's window: Oh My Pi moved it there when another message
	// interrupted the window. Results pair with calls by the host's pairing key,
	// so a Responses composite whose item half differs from its call's is still
	// that call's result, never a <stale-tool-result> note.
	const pairingId = piToolCallPairing(messages);
	const calls = new Set<string>();
	for (const value of messages) {
		const message = object(value);
		if (message?.role !== "assistant" || !Array.isArray(message.content))
			continue;
		for (const value of message.content) {
			const block = object(value);
			if (block?.type === "toolCall" && typeof block.id === "string")
				calls.add(pairingId(block.id));
		}
	}
	const transformed: PiChatHistoryStep[] = [];
	let pending = new Set<string>();
	let exactUnits = 0;
	for (let index = 0; index < messages.length; index++) {
		const message = object(messages[index]);
		if (!message) return undefined;
		if (
			(message.role === "bashExecution" ||
				message.role === "pythonExecution") &&
			message.excludeFromContext === true
		)
			continue;
		if (
			message.role === "assistant" ||
			message.role === "user" ||
			message.role === "developer"
		)
			pending = new Set();
		if (message.role === "assistant") {
			if (omitsAssistant(message, model, compat)) continue;
			if (Array.isArray(message.content))
				for (const value of message.content) {
					const block = object(value);
					if (block?.type === "toolCall" && typeof block.id === "string")
						pending.add(pairingId(block.id));
				}
		}
		if (
			message.role === "toolResult" &&
			typeof message.toolCallId === "string"
		) {
			pending.delete(pairingId(message.toolCallId));
			if (!calls.has(pairingId(message.toolCallId))) {
				// Unpaired results become <stale-tool-result> user messages only when no
				// earlier tool call is still awaiting a result. Freeze the note from this
				// managed pass. Later redaction/obfuscation changes its bytes and must
				// conservatively refuse rather than admit text the pass did not prepare.
				// transform-messages.ts:1395-1449.
				if (
					pending.size ||
					typeof message.toolName !== "string" ||
					!Array.isArray(message.content)
				)
					return undefined;
				const parts: string[] = [];
				for (const value of message.content) {
					const part = object(value);
					if (
						part?.type === "text" &&
						typeof part.text === "string" &&
						part.text.trim()
					)
						parts.push(part.text);
				}
				if (!parts.length) return undefined;
				const error = message.isError ? ' is-error="true"' : "";
				const template = `<stale-tool-result tool="${message.toolName}" id="${message.toolCallId}"${error}>\n${parts.join("\n")}\n</stale-tool-result>`;
				if (exactUnits + template.length > MAX_EXACT_UNITS) return undefined;
				// Oh My Pi's Chat encoder replaces unpaired UTF-16 surrogates with U+FFFD
				// before sending user text. UTF-8 round-tripping produces those same bytes.
				// openai-completions.ts:2397-2403.
				const text = new TextDecoder().decode(
					new TextEncoder().encode(template),
				);
				exactUnits += text.length;
				if (exactUnits > MAX_EXACT_UNITS) return undefined;
				transformed.push({ kind: "note", text });
				continue;
			}
		}
		transformed.push({ kind: "source", index });
	}
	const steps: PiChatHistoryStep[] = [];
	const bridges = piChatWritesBridges(model);
	// Whether the latest row the host wrote is a tool result. A message it leaves
	// out does not change that. `droppable` is the media row standing in between,
	// while the same would hold without it.
	let behindResult = false;
	let droppable: { bridgesWithoutMedia?: number } | undefined;
	let images: string[] = [];
	let media: unknown[] = [];
	const flushImages = () => {
		if (media.length) {
			const step: Extract<PiChatHistoryStep, { kind: "images" }> = {
				kind: "images",
				urls: images,
				...(media.length > images.length
					? { content: [{ type: "text", text: MEDIA_CAPTION }, ...media] }
					: {}),
			};
			if (bridges) {
				steps.push({ kind: "bridge" });
				step.bridgesWithoutMedia = 0;
				droppable = step;
			}
			steps.push(step);
			behindResult = false;
		}
		images = [];
		media = [];
	};
	const vision =
		model.input?.includes("image") === true && compat.stripImageInput !== true;
	for (const step of transformed) {
		const message =
			step.kind === "source" ? object(messages[step.index]) : undefined;
		if (message?.role !== "toolResult") {
			flushImages();
			// Everything else in the plan, shell commands, summaries and notes on
			// stale results included, reaches the converter as a user or developer
			// message.
			if (
				bridges &&
				message?.role !== "assistant" &&
				message?.role !== "system"
			) {
				if (behindResult) steps.push({ kind: "bridge" });
				else if (droppable?.bridgesWithoutMedia !== undefined)
					droppable.bridgesWithoutMedia++;
			}
			if (!piOmitsBlankUser(message)) {
				behindResult = false;
				droppable = undefined;
			}
		} else {
			behindResult = true;
			droppable = undefined;
		}
		steps.push(step);
		if (message?.role !== "toolResult" || !Array.isArray(message.content))
			continue;
		for (const value of message.content) {
			const block = object(value);
			const audio =
				block?.type === "audio" &&
				piChatToolAudio(block, model, ompHostVersion);
			if (audio) {
				media.push(audio);
				continue;
			}
			if (block?.type !== "image" || !vision) continue;
			// The Chat serializer collects images from adjacent tool results into one
			// captioned user message after all those results. Its exact position binds
			// the images to that result group, not to another turn or call.
			// openai-completions.ts:2706-2779.
			let url: string;
			if (typeof block.url === "string") url = block.url;
			else if (
				typeof block.data === "string" &&
				typeof block.mimeType === "string"
			)
				url = `data:${block.mimeType};base64,${block.data}`;
			else return undefined;
			exactUnits += url.length;
			if (exactUnits > MAX_EXACT_UNITS) return undefined;
			images.push(url);
			media.push({ type: "image_url", image_url: { url } });
		}
	}
	flushImages();
	return steps;
}

export function piMatchesChatImages(
	content: unknown,
	urls: readonly string[],
): boolean {
	if (!Array.isArray(content) || content.length !== urls.length + 1)
		return false;
	const caption = object(content[0]);
	if (
		caption?.type !== "text" ||
		caption.text !== IMAGE_CAPTION ||
		Object.keys(caption).length !== 2
	)
		return false;
	for (let i = 0; i < urls.length; i++) {
		const block = object(content[i + 1]);
		const image = object(block?.image_url);
		if (
			block?.type !== "image_url" ||
			Object.keys(block).length !== 2 ||
			!image ||
			Object.keys(image).length !== 1 ||
			image.url !== urls[i]
		)
			return false;
	}
	return true;
}
