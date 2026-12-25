import {
	PI_HISTORY_ORIGIN,
	piAgentHistory,
	piIsDeveloperHistory,
	piOmpExcludedCustom,
	piOmpIncomingAgentMessage,
	piOmpMentionedMedia,
} from "./pi-dispatch-agent-history";
import { piOmitsTruncatedAssistant } from "./pi-dispatch-assistant-history";
import type { PiChatHistoryModel } from "./pi-dispatch-chat-history";
import {
	piAppendGlyphNotice,
	piEncodeGlyphText,
	piHoldsGlyphToken,
	piOmpEncodesGlyphs,
} from "./pi-dispatch-glyph";
import {
	piOmpFoldedHistory,
	piOmpFoldsUserMessages,
} from "./pi-dispatch-omp-fold";
import {
	piOmpSteeringCustom,
	piOmpUserCustomRow,
	piOmpUserHistory,
} from "./pi-dispatch-omp-user";
import { piResponsesReplayedCalls } from "./pi-dispatch-responses-replay";
import {
	PI_OMP_RICH_TEXT_SINCE,
	PiRichTextRowText,
	piRichTextRowPattern,
} from "./pi-dispatch-rich-text-row";
import { piToolCallWireId } from "./pi-dispatch-tool-ids";
import {
	piReadsVideo,
	piResponsesAudio,
	piResponsesToolMedia,
	piResponsesVideo,
} from "./pi-dispatch-tool-media";
import { piWithoutMarkupSpaces } from "./pi-dispatch-zero-width";
import { piOmpWrittenText } from "./pi-foreign-native-text";
import { ompVersionBefore } from "./pi-harness-kind";
import { piUserRowFromRichText } from "./rich-text-parts-pi";

function object(value: unknown): Record<string, unknown> | undefined {
	return value && typeof value === "object" && !Array.isArray(value)
		? (value as Record<string, unknown>)
		: undefined;
}

/** A text block's content: a string, or the parts of a text built from rich text. */
type TailText = string | PiRichTextRowText;

const isTailText = (value: unknown): value is TailText =>
	typeof value === "string" || value instanceof PiRichTextRowText;

/** The text with `change` applied to each string that is known exactly. */
function mapText(value: TailText, change: (text: string) => string): TailText {
	if (typeof value === "string") return change(value);
	return new PiRichTextRowText(
		value.tokens.map((token) =>
			"exact" in token
				? { exact: change(token.exact) }
				: "close" in token
					? { open: change(token.open), close: change(token.close) }
					: { ...token, open: change(token.open) },
		),
	);
}

/** The texts one behind the other, a line break between two. */
function joinText(texts: readonly TailText[]): TailText {
	if (texts.every((value) => typeof value === "string"))
		return texts.join("\n");
	const tokens = texts.flatMap((value, index) => [
		...(index ? [{ exact: "\n" }] : []),
		...(typeof value === "string" ? [{ exact: value }] : value.tokens),
	]);
	return new PiRichTextRowText(tokens);
}

// The notes of pi-ai providers/vision-guard.ts for a block the model cannot take.
const OMITTED_IMAGE = "[image omitted: model does not support vision]";
const OMITTED_AUDIO = "[audio omitted: model does not support audio]";
const OMITTED_VIDEO = "[video omitted: model does not support video]";
// The output Oh My Pi gives a call left without one (repairOrphanResponsesToolCalls,
// openai-shared.ts:1701-1702 in 18.19.0 and 18.20.0, :1704-1705 in 18.20.3).
const ORPHAN_TOOL_CALL_PLACEHOLDER =
	"[No tool output recorded: the tool call was interrupted before it produced a result.]";

/**
 * The items Oh My Pi puts between the response it continues and the tail when
 * it replays that response's stored items with other calls than the message
 * has (a reused call id; see pi-dispatch-responses-replay): a placeholder output
 * for the last stored call when no output of the tail answers it, then each
 * call the stored items lack, encoded as convertResponsesAssistantMessage
 * encodes it. Empty when the replay sends the message's own calls; undefined
 * when OMP could not continue the response (a placeholder would land inside
 * it) or the appended calls cannot be encoded here.
 *
 * `outputs` are the wire ids of the tail's tool outputs, renamed the way
 * transformMessages renames them. Same in pi-ai 18.19.0, 18.20.0 and 18.20.3:
 * openai-shared.ts:2405-2429 (18.20.3 :2452-2476) appends the calls,
 * :2788-2795 (:2841-2848) encodes them, :1718-1761 (:1721-1764) repairs, and
 * buildResponsesDeltaInput :4520-4552 (:4573-4605) sends what follows the
 * continued response.
 */
function replayedTurnItems(
	assistant: Record<string, unknown>,
	responseItems: readonly unknown[],
	outputs: ReadonlySet<string>,
	model: PiChatHistoryModel,
): { items: unknown[]; calls: Map<string, string> } | undefined {
	const blocks = Array.isArray(assistant.content)
		? assistant.content.map(object)
		: [];
	const calls = blocks.flatMap((block) =>
		block?.type === "toolCall" && typeof block.id === "string" ? [block] : [],
	);
	const replayed = piResponsesReplayedCalls(
		assistant,
		calls.map((block) => block.id as string),
		calls.map((block) =>
			piToolCallWireId(block.id as string, model, assistant),
		),
		model,
	);
	const types = new Map<string, string>();
	if (!replayed) return { items: [], calls: types };
	const items: unknown[] = [];
	const orphans = replayed.wireCalls
		.slice(0, replayed.stored)
		.flatMap((id, index) => (outputs.has(id) ? [] : [index]));
	if (orphans.length) {
		// The placeholder follows its call. Only after the last stored item does
		// it leave the continued response intact; elsewhere OMP sends the full
		// request instead.
		const last = object(responseItems.at(-1));
		const id = replayed.wireCalls[orphans[0]];
		if (
			orphans.length !== 1 ||
			orphans[0] !== replayed.stored - 1 ||
			(last?.type !== "function_call" && last?.type !== "custom_tool_call") ||
			last.call_id !== id
		)
			return undefined;
		items.push({
			type:
				last.type === "custom_tool_call"
					? "custom_tool_call_output"
					: "function_call_output",
			call_id: id,
			output: ORPHAN_TOOL_CALL_PLACEHOLDER,
		});
	}
	// A tool-name prefix needs the catalog's name limit, which is not known here.
	if (object(model.compat)?.toolNamePrefix) return undefined;
	for (let index = replayed.stored; index < replayed.calls.length; index++) {
		const id = replayed.wireCalls[index];
		const block = calls.find((call) => call.id === replayed.calls[index]);
		// Custom and computer calls encode differently; a call the tail does not
		// answer gets an output this encoder does not model.
		if (
			!block ||
			typeof block.name !== "string" ||
			block.customWireName !== undefined ||
			object(block.providerMetadata)?.type === "computer" ||
			!outputs.has(id)
		)
			return undefined;
		items.push({
			type: "function_call",
			call_id: id,
			name: block.name,
			...(block.namespace ? { namespace: block.namespace } : {}),
			arguments: JSON.stringify(block.arguments) ?? "null",
		});
		types.set(id, "function_call");
	}
	return { items, calls: types };
}

/**
 * The rows of a message whose text Oh My Pi writes itself, or undefined when the
 * message is of another kind. Throws when its fields cannot be read. A
 * compaction summary is not among them: the host puts it first in the history,
 * so the request that carries it never continues an earlier response.
 */
function writtenRows(
	message: Record<string, unknown>,
	model: PiChatHistoryModel,
	ompHostVersion: string | undefined,
): Record<string, unknown>[] | undefined {
	const text = (source: Record<string, unknown>) => ({
		type: "text",
		text: piOmpWrittenText(source, ompHostVersion),
	});
	switch (message.role) {
		case "bashExecution":
		case "pythonExecution":
			return message.excludeFromContext
				? []
				: [
						{
							role: "user",
							content: [
								text(message),
								...(message.role === "bashExecution" &&
								Array.isArray(message.images)
									? message.images
									: []),
							],
						},
					];
		case "branchSummary":
			return [{ role: "user", content: [text(message)] }];
		case "fileMention":
			// Text files in a developer row, media files in a user row behind it.
			return piAgentHistory([message], model.api, ompHostVersion).map(
				(value) => {
					const row = object(value);
					const files = object(row && Reflect.get(row, PI_HISTORY_ORIGIN));
					if (!row || !files || !Array.isArray(row.content))
						throw new Error("unreadable file mention");
					return {
						role: piIsDeveloperHistory(row) ? "developer" : "user",
						content: [text(files), ...row.content.slice(1)],
					};
				},
			);
		default:
			return undefined;
	}
}

/**
 * Whether Oh My Pi may describe an image of this tail message in words for a
 * model that cannot see it. The images of its own summaries are left alone.
 */
export function piTailHoldsImage(
	value: unknown,
	ompHostVersion?: string,
): boolean {
	const message = object(value);
	const blocks =
		message?.role === "bashExecution"
			? message.images
			: message?.role === "fileMention" && Array.isArray(message.files)
				? message.files.flatMap((file) =>
						piOmpMentionedMedia(object(file), ompHostVersion),
					)
				: message?.content;
	return (
		Array.isArray(blocks) &&
		blocks.some((block) => object(block)?.type === "image")
	);
}

/**
 * Put the date reminder where Oh My Pi's DateCwdReminderInjector puts a changed
 * one: in front of the newest user row of the tail, or in a developer row
 * behind its last row when there is none (pi-coding-agent
 * session/date-cwd-reminder.ts, the same places from 18.12.0 to 19.8.12). The
 * injector works on the converted messages, before a tool result takes any in.
 */
function withReminder(
	rows: Record<string, unknown>[],
	reminder: string,
): Record<string, unknown>[] {
	let index = rows.length - 1;
	while (index >= 0 && rows[index].role !== "user") index--;
	if (index < 0) return [...rows, { role: "developer", content: reminder }];
	const { content } = rows[index];
	const reminded = [...rows];
	reminded[index] = {
		...rows[index],
		content:
			typeof content === "string"
				? `${reminder}\n\n${content}`
				: [
						{ type: "text", text: reminder },
						...(Array.isArray(content) ? content : []),
					],
	};
	return reminded;
}

/**
 * The rows with their texts as the check reads them: when `glyphs` is set, with
 * the icons rewritten as the host does before its provider encodes them and
 * `notice` behind the first text that changes (pi-dispatch-glyph.ts), and
 * without the spaces the host adds (pi-dispatch-zero-width.ts). A text built
 * from rich text is no plain string here, so the rows are changed here instead
 * of the messages they came from.
 */
function comparedRows(
	rows: Record<string, unknown>[],
	glyphs: boolean,
	notice: string | undefined,
): Record<string, unknown>[] {
	let pending = notice;
	const encode = (value: TailText): TailText => {
		let changed = false;
		const encoded = mapText(value, (text) => {
			const result = glyphs ? piEncodeGlyphText(text) : text;
			changed ||= glyphs && piHoldsGlyphToken(result);
			return piWithoutMarkupSpaces(result);
		});
		if (!changed || pending === undefined) return encoded;
		const behind = piAppendGlyphNotice("", pending);
		pending = undefined;
		return typeof encoded === "string"
			? encoded + behind
			: new PiRichTextRowText([...encoded.tokens, { exact: behind }]);
	};
	return rows.map((row) => ({
		...row,
		content:
			typeof row.content === "string"
				? encode(row.content)
				: Array.isArray(row.content)
					? row.content.map((value) => {
							const block = object(value);
							return block?.type === "text" && isTailText(block.text)
								? { ...block, text: encode(block.text) }
								: value;
						})
					: row.content,
	}));
}

/**
 * Encode only the appended user/developer messages and paired tool results.
 * Unlike the full-request structural fence, a stored-response continuation must
 * prove the complete delta content. If a host rewrite cannot be represented,
 * refuse the continuation rather than passing the rewritten content through.
 * OMP 18.12.3: openai-codex-responses.ts:4989-5024,5091-5102;
 * openai-shared.ts:1843-1892,2671-2784; utils/harmony-leak.ts:23-57.
 *
 * `messages` and `assistant` carry the call and result ids transformMessages
 * gives them (piDeduplicatedToolCallIds). When the continued response reused a
 * call id, the delta starts with the items replayedTurnItems describes.
 *
 * `reminder` is the text of a date reminder the host adds to this tail, and
 * `glyphNotice` its notice about rewritten icons when the tail holds the first.
 */
export function piEncodeChainTail(
	messages: readonly unknown[],
	assistant: Record<string, unknown>,
	responseItems: readonly unknown[],
	model: PiChatHistoryModel & { identity?: unknown },
	ompHostVersion?: string,
	reminder?: string,
	glyphNotice?: string,
): unknown[] | undefined {
	const harmony = object(model.identity)?.class === "gpt-oss";
	const text = (value: string) => {
		const wellFormed = value.replace(
			/[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/g,
			"\uFFFD",
		);
		return harmony
			? wellFormed.replace(
					/<\|(start|end|message|channel|constrain|return|call)\|>/g,
					"<\\|$1\\|>",
				)
			: wellFormed;
	};
	/** The text of a tool output, in JSON where the model needs that. */
	const toolOutput = (
		values: readonly TailText[],
		result: Record<string, unknown>,
	): TailText => {
		const joined = mapText(joinText(values), text);
		// openai-shared.ts wrapToolResultAsJson; the switch is newer than 19.1.0.
		if (!object(model.compat)?.wrapToolResultJson) return joined;
		const [open, close] = [`{"${result.isError ? "error" : "output"}":"`, '"}'];
		const inner = mapText(joined, (part) => JSON.stringify(part).slice(1, -1));
		return typeof inner === "string"
			? open + inner + close
			: new PiRichTextRowText([
					{ exact: open },
					...inner.tokens,
					{ exact: close },
				]);
	};
	const supportsImages = model.input?.includes("image") === true;
	const image = (block: Record<string, unknown>) => {
		const detail =
			block.detail === "original" &&
			object(model.compat)?.supportsImageDetailOriginal !== true
				? "auto"
				: (block.detail ?? "auto");
		const file = object(block.providerFile);
		if (file?.provider === "openai" && typeof file.id === "string" && file.id)
			return { type: "input_image", detail, file_id: file.id };
		if (
			typeof block.url !== "string" &&
			(typeof block.mimeType !== "string" || typeof block.data !== "string")
		)
			return undefined;
		return {
			type: "input_image",
			detail,
			image_url: block.url ?? `data:${block.mimeType};base64,${block.data}`,
		};
	};
	const outputs = new Set<string>();
	for (const value of messages) {
		const message = object(value);
		if (
			message?.role !== "toolResult" ||
			typeof message.toolCallId !== "string"
		)
			continue;
		const id = piToolCallWireId(message.toolCallId, model, assistant);
		if (id) outputs.add(id);
	}
	const replayed = replayedTurnItems(assistant, responseItems, outputs, model);
	if (!replayed) return undefined;
	// The rows Oh My Pi makes of the messages, before the provider encodes them.
	const rows: Record<string, unknown>[] = [];
	for (const value of messages) {
		let message = object(value);
		if (!message || message.providerPayload !== undefined) return undefined;
		// OMP omits an interrupted assistant with no text or tool call, unless
		// it carries request controls the next request must replay.
		// coding-agent messages.ts, case "assistant" (v19.4.3): userInterrupted
		// && !interruptedNext && source.content.length === 0 &&
		// m.requestControls === undefined returns [].
		if (
			message.role === "assistant" &&
			piOmitsTruncatedAssistant(message) &&
			!(
				message.stopReason === "aborted" &&
				message.requestControls !== undefined
			)
		)
			continue;
		// Oh My Pi 19.4.2 and later builds this row from `richText`, not from
		// `content`: its text is matched by the list's exact strings around the
		// atoms it renders. Older hosts ignore the field.
		if (
			piUserRowFromRichText(message) &&
			!ompVersionBefore(ompHostVersion, PI_OMP_RICH_TEXT_SINCE)
		) {
			const pattern = harmony ? undefined : piRichTextRowPattern(message);
			if (!pattern || "refusal" in pattern) return undefined;
			rows.push({
				role: "user",
				content: [
					{ type: "text", text: new PiRichTextRowText(pattern.tokens) },
					...(Array.isArray(message.content)
						? message.content.filter((part) => object(part)?.type !== "text")
						: []),
				],
			});
			continue;
		}
		try {
			const written = writtenRows(message, model, ompHostVersion);
			if (written) {
				rows.push(...written);
				continue;
			}
		} catch {
			return undefined;
		}
		message = piOmpUserHistory(message, ompHostVersion);
		if (message.role === "custom" || message.role === "hookMessage") {
			// The context hook sees the persisted custom message, before OMP turns
			// it into a provider row. A message the host leaves out has no row.
			if (piOmpExcludedCustom(message, ompHostVersion, model)) continue;
			if (typeof message.customType !== "string") return undefined;
			if (piOmpIncomingAgentMessage(message, ompHostVersion)) {
				// One user row on every Responses provider, images included.
				const row = object(
					piAgentHistory([message], model.api, ompHostVersion)[0],
				);
				if (!row) return undefined;
				message = row;
			} else if (
				message.role === "custom" &&
				message.attribution === "user" &&
				(message.customType === "skill-prompt" ||
					piOmpSteeringCustom(message, ompHostVersion))
			) {
				// The user's own prompts. Every other kind, such as the hidden notice
				// that names an attached audio or video file, is a developer row with
				// its own content whoever it is attributed to (convertToLlm case
				// "custom").
				const row = piOmpUserCustomRow(message, ompHostVersion);
				if (!row) return undefined;
				// The host sends a skill prompt's text as a block, blank or not, and
				// leaves the text of a guest's prompt as it is.
				message = {
					...row,
					content:
						typeof row.content === "string" &&
						message.customType === "skill-prompt"
							? [{ type: "text", text: row.content }]
							: row.content,
				};
			} else {
				// Do not guess rows for image-bearing messages that expand to more
				// than one provider item.
				const converted = piAgentHistory([message], model.api, ompHostVersion);
				const developer = object(converted[0]);
				if (
					converted.length !== 1 ||
					!developer ||
					!piIsDeveloperHistory(developer)
				)
					return undefined;
				message = { ...developer, role: "developer" };
			}
		}
		// Any other message has a text only the host knows, so it may not reach
		// the folding below either.
		if (!["user", "developer", "toolResult"].includes(String(message.role)))
			return undefined;
		rows.push(message);
	}
	const items: unknown[] = [...replayed.items];
	const plain = reminder === undefined ? rows : withReminder(rows, reminder);
	const reminded = comparedRows(
		plain,
		piOmpEncodesGlyphs(model, ompHostVersion),
		glyphNotice,
	);
	// Only the custom API names of other extensions leave open whether the host
	// folds, and a request of theirs never continues a stored response.
	const history =
		piOmpFoldsUserMessages(model, ompHostVersion) === "always"
			? piOmpFoldedHistory(reminded, ompHostVersion)
			: reminded;
	const supportsAudio = model.input?.includes("audio") === true;
	const readsVideo = piReadsVideo(model);
	// Audio and video a tool result cannot hold follow the run of results in a
	// user message of their own.
	let toolMedia: unknown[] = [];
	const flushToolMedia = () => {
		if (toolMedia.length) items.push({ role: "user", content: toolMedia });
		toolMedia = [];
	};
	for (const value of history) {
		const message = object(value);
		if (!message) return undefined;
		const user = message.role !== "toolResult";
		if (user) flushToolMedia();
		const content =
			typeof message.content === "string" && user
				? [{ type: "text", text: message.content }]
				: message.content;
		if (!Array.isArray(content)) return undefined;
		const texts: TailText[] = [];
		const images: unknown[] = [];
		const ordered: unknown[] = [];
		const media: unknown[] = [];
		const addText = (value: TailText) => {
			texts.push(value);
			ordered.push({ type: "input_text", text: toolOutput([value], message) });
		};
		for (const value of content) {
			let block = object(value);
			if (block?.type === "audio" || block?.type === "video") {
				const { type, videoId, preview } = block;
				if (type === "audio" ? supportsAudio : readsVideo) {
					if (user)
						media.push(
							type === "audio"
								? piResponsesAudio(block)
								: piResponsesVideo(block),
						);
					else
						addText(
							type === "audio"
								? "(audio attached in following user message)"
								: `(video attached in following user message; inspect via video_read with video_id="${videoId}")`,
						);
					continue;
				}
				block =
					type === "video" && object(preview)
						? object(preview)
						: {
								type: "text",
								text: type === "audio" ? OMITTED_AUDIO : OMITTED_VIDEO,
							};
			}
			if (block?.type === "text" && isTailText(block.text)) {
				addText(block.text);
			} else if (block?.type === "image") {
				const encoded = image(block);
				if (!encoded) return undefined;
				images.push(encoded);
				if (supportsImages) ordered.push(encoded);
			} else return undefined;
		}
		if (user) {
			// User input groups text, then images, then audio and video; tool output
			// retains block order.
			const input: unknown[] = texts
				.filter((value) => typeof value !== "string" || value.trim())
				.map((value) => ({ type: "input_text", text: mapText(value, text) }));
			if (supportsImages) input.push(...images);
			input.push(...media);
			if (images.length && !supportsImages)
				input.push({ type: "input_text", text: OMITTED_IMAGE });
			// Codex keeps the role of a developer message; plain and Azure Responses
			// send it as user.
			const role =
				model.api === "openai-codex-responses" ? message.role : "user";
			if (input.length) items.push({ role, content: input });
			continue;
		}
		if (
			typeof message.toolCallId !== "string" ||
			message.providerMetadata !== undefined
		)
			return undefined;
		const id = piToolCallWireId(message.toolCallId, model, assistant);
		const callType = id
			? (replayed.calls.get(id) ??
				responseItems.map(object).find((item) => item?.call_id === id)?.type)
			: undefined;
		if (
			!id ||
			(callType !== "function_call" && callType !== "custom_tool_call")
		)
			return undefined;
		if (images.length && !supportsImages) {
			const only = texts.length === 1 ? texts[0] : undefined;
			// An empty text leaves no line of its own in front of the note.
			if (only === "") texts.pop();
			texts.push(OMITTED_IMAGE);
		}
		const output =
			images.length && supportsImages ? ordered : toolOutput(texts, message);
		items.push({
			type:
				callType === "custom_tool_call"
					? "custom_tool_call_output"
					: "function_call_output",
			call_id: id,
			output,
		});
		toolMedia.push(...piResponsesToolMedia(message, model, ompHostVersion));
	}
	flushToolMedia();
	return items;
}
