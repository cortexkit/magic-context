import { PI_HISTORY_ORIGIN } from "./pi-dispatch-agent-history";
import { piOmpSkillRow } from "./pi-dispatch-omp-user";
import { PI_OMP_RICH_TEXT_SINCE } from "./pi-dispatch-rich-text-row";
import { ompVersionBefore } from "./pi-harness-kind";
import { piUserRowFromRichText } from "./rich-text-parts-pi";

/*
 * Oh My Pi's rewriting of icon characters (@oh-my-pi/pi-ai
 * src/utils/glyph-codec.ts, applyGlyphCodec). Claude models cannot see
 * private-use characters, which icon fonts use, so from 18.0.0 on the host
 * changes the text of a request for them after the context hook and before the
 * provider's converter runs:
 *
 * - each private-use character becomes a token such as `⟦Uf0297⟧`;
 * - text that looks like such a token already gets its opening bracket
 *   replaced by `⟦E⟧`, so the two stay apart;
 * - one notice that explains the tokens is put behind the first text that
 *   changed, in the order system prompt, tool descriptions, messages.
 *
 * This happens to the text of every message and to the arguments of tool
 * calls, their keys included, but never to thinking. The same rules hold from
 * 18.0.0 to 19.8.14.
 *
 * The request check applies the same rules to the prepared messages before it
 * predicts what the provider's converter makes of them. It never turns the
 * tokens of a request back into characters, so a request with anything
 * unexpected in it is still refused.
 */

type Fields = Record<string, unknown>;
type Change = (text: string) => string;

function object(value: unknown): Fields | undefined {
	return value && typeof value === "object" && !Array.isArray(value)
		? (value as Fields)
		: undefined;
}

const GLYPH_CODEC_SINCE = [18, 0, 0] as const;
/**
 * Whether a text may hold something the host changes: a private-use character,
 * the first half of one from the two upper planes, or an opening bracket. It
 * runs over every text of a chat, most of which have none of these, and reads
 * single code units because that is several times faster than whole characters.
 */
const MAY_CHANGE = /[\uDB80-\uDBFF\uE000-\uF8FF⟦]/;
const REPLACED =
	/([\uE000-\uF8FF\u{F0000}-\u{FFFFD}\u{100000}-\u{10FFFD}])|⟦(?=(?:U[0-9a-fA-F]{4,6}|E)⟧)/gu;
/**
 * A token the host wrote. Text that held one before is escaped, so an encoded
 * text matches exactly when the host changed it.
 */
const TOKEN = /⟦(?:U[0-9a-f]{4,6}|E)⟧/;
/** The notice, known by its tags; its wording belongs to the host. */
const NOTICE =
	/<glyph-tokens>\n(?:(?!<\/?glyph-tokens>)[\s\S])+\n<\/glyph-tokens>/g;
const NOTICE_TAG = "<glyph-tokens>";

/**
 * The notice as every version from 18.0.0 to 19.8.14 words it (pi-ai
 * src/utils/glyph-notice.md). Only for Cursor, whose request names a message
 * by the hash of its text, so that the notice cannot be read from it.
 */
export const PI_OMP_GLYPH_NOTICE =
	"<glyph-tokens>\nSome content in this session contains icon characters (private-use Unicode, e.g. nerd font glyphs) that cannot be shown to you directly. Each such character appears as an opaque token like ⟦Ue0a0⟧ — one token is exactly one character. When copying, moving, or preserving surrounding text, copy each token byte-for-byte. Never invent tokens, alter their hex digits, or expand them into anything else. Writing a token in tool arguments writes the original character. To write the literal text ⟦Ue0a0⟧ rather than the character, escape it as ⟦E⟧Ue0a0⟧.\n</glyph-tokens>\n";

/** Whether the running Oh My Pi rewrites icon characters for this model. */
export function piOmpEncodesGlyphs(
	model: unknown,
	ompHostVersion?: string,
): boolean {
	return (
		!!object(model)?.requiresGlyphTokenization &&
		!ompVersionBefore(ompHostVersion, GLYPH_CODEC_SINCE)
	);
}

/** One text as the host sends it, without the notice (encodeGlyphText). */
export function piEncodeGlyphText(text: string): string {
	return MAY_CHANGE.test(text)
		? text.replace(REPLACED, (_match, glyph?: string) =>
				glyph === undefined
					? "⟦E⟧"
					: `⟦U${glyph.codePointAt(0)?.toString(16)}⟧`,
			)
		: text;
}

/** Whether this text holds an icon itself, which no text the host rewrote does. */
export function piHoldsIcon(text: string): boolean {
	return (
		MAY_CHANGE.test(text) &&
		/[\uE000-\uF8FF\u{F0000}-\u{FFFFD}\u{100000}-\u{10FFFD}]/u.test(text)
	);
}

/** Whether the host changed this text, which is given as it was sent. */
export function piHoldsGlyphToken(text: string): boolean {
	return text.includes("⟦") && TOKEN.test(text);
}

/** How the host puts its notice behind a text (appendGlyphNotice). */
export function piAppendGlyphNotice(text: string, notice: string): string {
	return `${text}\n\n${notice}`;
}

/** The text without a notice that stands behind it, for comparing it with session content. */
export function piWithoutGlyphNotice(text: string): string {
	if (!text.includes(NOTICE_TAG)) return text;
	const notice = text.match(NOTICE)?.at(-1);
	const end = notice === undefined ? "" : piAppendGlyphNotice("", notice);
	return end && text.trimEnd().endsWith(end)
		? text.trimEnd().slice(0, -end.length)
		: text;
}

/** A change that puts the notice behind the first text that holds a token. */
function noticeOnce(notice: string): Change {
	let placed = false;
	return (text) => {
		if (placed || !piHoldsGlyphToken(text)) return text;
		placed = true;
		return piAppendGlyphNotice(text, notice);
	};
}

function plain(value: unknown): Fields | undefined {
	const record = object(value);
	if (!record) return undefined;
	const prototype = Object.getPrototypeOf(record);
	return prototype === Object.prototype || prototype === null
		? record
		: undefined;
}

/** `change` on every string in `value`, keys included and each key before its value (transformValue). */
function mapValue(value: unknown, change: Change): unknown {
	if (typeof value === "string") return change(value);
	if (Array.isArray(value)) {
		const output = value.map((item) => mapValue(item, change));
		return output.some((item, index) => item !== value[index]) ? output : value;
	}
	const record = plain(value);
	if (!record) return value;
	let changed = false;
	const output: Fields = {};
	for (const key in record) {
		const name = change(key);
		const item = mapValue(record[key], change);
		changed ||= name !== key || item !== record[key];
		output[name] = item;
	}
	return changed ? output : value;
}

/** `change` on a content string or on the text blocks and tool calls of a content list. */
function mapContent(content: unknown, change: Change): unknown {
	if (typeof content === "string") return change(content);
	if (!Array.isArray(content)) return content;
	let output: unknown[] | undefined;
	for (const [index, value] of content.entries()) {
		const block = object(value);
		let mapped = value;
		if (block?.type === "text" && typeof block.text === "string") {
			const text = change(block.text);
			if (text !== block.text) mapped = { ...block, text };
		} else if (block?.type === "toolCall") {
			const args = mapValue(block.arguments, change);
			if (args !== block.arguments) mapped = { ...block, arguments: args };
		}
		if (mapped === value) continue;
		output ??= content.slice();
		output[index] = mapped;
	}
	return output ?? content;
}

/**
 * The fields Oh My Pi writes a message's text from, in the order the texts
 * stand in the message it sends. A field that is a list holds blocks.
 */
const TEXT_FIELDS = [
	"content",
	"summary",
	"retainedPrompts",
	"blocks",
	"command",
	"code",
	"output",
] as const;

/** `change` on every text of a message; the message itself when nothing changed. */
function mapMessage(message: Fields, change: Change): Fields {
	let output = message;
	const set = (key: string, value: unknown) => {
		if (value === message[key]) return;
		if (output === message) output = { ...message };
		output[key] = value;
	};
	for (const field of TEXT_FIELDS)
		if (message[field] !== undefined)
			set(field, mapContent(message[field], change));
	if (message.richText) set("richText", mapValue(message.richText, change));
	if (message.role === "fileMention" && Array.isArray(message.files)) {
		const files = message.files.map((value) => {
			const file = object(value);
			if (!file) return value;
			const { path, content } = file;
			const mapped = {
				path: typeof path === "string" ? change(path) : path,
				content: typeof content === "string" ? change(content) : content,
			};
			return mapped.path === path && mapped.content === content
				? value
				: { ...file, ...mapped };
		});
		if (
			files.some((file, index) => file !== (message.files as unknown[])[index])
		)
			set("files", files);
	}
	// Some custom messages keep a part of their text in the details: a skill
	// prompt its rich text (piOmpSkillRichText), and a voice request what was
	// spoken before it (piOmpVoiceRows).
	const details = object(message.details);
	if (message.role === "custom" && details) {
		let mapped = details;
		for (const key of ["bodyRichText", "argsRichText", "conversation"]) {
			const value = mapValue(details[key], change);
			if (value !== details[key]) mapped = { ...mapped, [key]: value };
		}
		set("details", mapped);
	}
	return output;
}

/**
 * The prepared messages with their texts as the host sends them, without the
 * notice. Returns `messages` itself when the host changes none of them, which
 * is one scan without copies. Otherwise every message in the list is a copy,
 * down to its blocks: the list is read again when the request is there, and by
 * then another extension may have edited the messages in place.
 */
export function piGlyphEncodedMessages(
	messages: readonly unknown[],
): readonly unknown[] {
	let changed = false;
	const encoded = messages.map((value) => {
		const message = object(value);
		if (!message) return value;
		const output = mapMessage(message, piEncodeGlyphText);
		changed ||= output !== message;
		return output;
	});
	if (!changed) return messages;
	return encoded.map((value) => {
		const message = object(value);
		return !message
			? value
			: {
					...message,
					...(Array.isArray(message.content)
						? {
								content: message.content.map((block) =>
									object(block) ? { ...block } : block,
								),
							}
						: {}),
				};
	});
}

const NOTICE_BEHIND_TEXT = Symbol("glyph notice behind host-written text");

/**
 * The notice the host puts behind this message's text, for a message whose
 * text the host writes itself or builds from rich text, so that no prepared
 * text could take it.
 */
export function piGlyphNoticeBehind(message: object): string | undefined {
	return Reflect.get(message, NOTICE_BEHIND_TEXT) as string | undefined;
}

/**
 * Whether the host leaves this message out, or replaces its text by a fixed
 * one, before it rewrites the icons (agent-core src/replay-policy.ts and
 * coding-agent src/session/messages.ts). The notice then goes to a later text.
 */
function neverEncoded(message: Fields, ompHostVersion?: string): boolean {
	if (message.role === "assistant") {
		const stop = object(message.stopDetails)?.type;
		return (
			message.stopReason === "error" &&
			(stop === "refusal" || stop === "sensitive")
		);
	}
	if (message.role === "toolResult") {
		const details = object(message.details);
		return (
			message.collapsedAt !== undefined ||
			(details?.__synthetic === true &&
				details.source === "assistant_stop_error" &&
				!ompVersionBefore(ompHostVersion, [19, 0, 1]))
		);
	}
	if (message.role === "bashExecution" || message.role === "pythonExecution")
		return !!message.excludeFromContext;
	// A model that needs its icons rewritten is a Claude model, and none of those
	// gets the quote of another model's interrupted thinking.
	return (
		message.customType === "interrupted-thinking" &&
		!ompVersionBefore(ompHostVersion, [19, 2, 0])
	);
}

/** The message with the notice behind its first changed text, or undefined when none changed. */
function noticedMessage(
	message: Fields,
	notice: string,
	ompHostVersion?: string,
): Fields | undefined {
	const origin = object(Reflect.get(message, PI_HISTORY_ORIGIN));
	const source = origin ?? message;
	const { role } = source;
	const rich =
		piUserRowFromRichText(source) &&
		!ompVersionBefore(ompHostVersion, PI_OMP_RICH_TEXT_SINCE);
	const written =
		rich ||
		role === "bashExecution" ||
		role === "pythonExecution" ||
		role === "fileMention" ||
		((role === "branchSummary" || role === "compactionSummary") &&
			source.blocks === undefined &&
			source.retainedPrompts === undefined) ||
		(!!origin &&
			role === "custom" &&
			(origin.customType !== "skill-prompt" ||
				!!piOmpSkillRow(origin, ompHostVersion)));
	if (!written) {
		const noticed = mapMessage(message, noticeOnce(notice));
		if (!origin) return noticed === message ? undefined : noticed;
		const noticedOrigin = mapMessage(origin, noticeOnce(notice));
		return noticedOrigin === origin
			? undefined
			: { ...noticed, [PI_HISTORY_ORIGIN]: noticedOrigin };
	}
	let changed = false;
	// The host does not read the content of a message it builds from rich text.
	mapMessage(rich ? { richText: source.richText } : source, (text) => {
		changed ||= piHoldsGlyphToken(text);
		return text;
	});
	return changed ? { ...message, [NOTICE_BEHIND_TEXT]: notice } : undefined;
}

/**
 * The encoded messages with the notice where the host puts it: behind the
 * first changed text of the first changed message. `history` are the messages
 * in the rows the host's own conversion gives them (piAgentHistory).
 */
export function piWithGlyphNotice(
	history: readonly unknown[],
	notice: string | undefined,
	ompHostVersion?: string,
): readonly unknown[] {
	if (notice === undefined) return history;
	for (const [index, value] of history.entries()) {
		const message = object(value);
		if (!message || neverEncoded(message, ompHostVersion)) continue;
		const noticed = noticedMessage(message, notice, ompHostVersion);
		if (!noticed) continue;
		const output = history.slice();
		output[index] = noticed;
		return output;
	}
	return history;
}

/** The texts of a system prompt field, in any provider's form. */
function* promptTexts(value: unknown): Generator<string> {
	if (typeof value === "string") yield value;
	else if (Array.isArray(value))
		for (const part of value) yield* promptTexts(part);
	else {
		const part = object(value);
		if (!part) return;
		yield* promptTexts(part.text);
		yield* promptTexts(part.parts);
		yield* promptTexts(part.content);
	}
}

/** The descriptions of the tools themselves; the host leaves those inside a schema alone. */
function* toolTexts(value: unknown): Generator<string> {
	if (Array.isArray(value)) {
		for (const tool of value) yield* toolTexts(tool);
		return;
	}
	const tool = object(value);
	if (!tool) return;
	if (typeof tool.description === "string") yield tool.description;
	for (const key of [
		"function",
		"functionDeclarations",
		"toolSpec",
		"toolSpecification",
		"tools",
	])
		yield* toolTexts(tool[key]);
}

/** Every text of a request that the host encodes before the messages. */
function* instructionTexts(body: Fields): Generator<string> {
	const request = object(body.request);
	for (const part of [
		body,
		request,
		object(body.config),
		object(request?.config),
	])
		if (part) {
			yield* promptTexts(part.system);
			yield* promptTexts(part.instructions);
			yield* promptTexts(part.systemInstruction);
			yield* toolTexts(part.tools);
			yield* toolTexts(part.toolConfig);
		}
	const rows = Array.isArray(body.messages) ? body.messages : body.input;
	if (Array.isArray(rows))
		for (const value of rows) {
			const row = object(value);
			if (row?.role !== "system" && row?.role !== "developer") break;
			yield* promptTexts(row.content);
		}
	const kiro = object(
		object(object(body.conversationState)?.currentMessage)?.userInputMessage,
	);
	yield* toolTexts(object(kiro?.userInputMessageContext)?.tools);
}

/** Every notice in the strings of `value`, also inside JSON written as text, with the string it stands in. */
function* notices(
	value: unknown,
	depth = 0,
): Generator<{ notice: string; text: string }> {
	if (typeof value === "string") {
		if (!value.includes(NOTICE_TAG)) return;
		for (const notice of value.match(NOTICE) ?? [])
			yield { notice, text: value };
		if (/^\s*[{[]/.test(value)) {
			let parsed: unknown;
			try {
				parsed = JSON.parse(value);
			} catch {
				return;
			}
			yield* notices(parsed, depth + 1);
		}
		return;
	}
	if (!value || typeof value !== "object" || depth > 64) return;
	for (const [key, item] of Object.entries(value)) {
		yield* notices(key, depth + 1);
		yield* notices(item, depth + 1);
	}
}

/** Whether this text, given as it was sent, is the one that took the notice. */
export function piTookGlyphNotice(text: string): boolean {
	return text.includes(NOTICE_TAG) && piHoldsGlyphToken(text);
}

/**
 * A notice quoted in the conversation is rewritten like any other text, so the
 * tokens it explains are escaped there. The host's own shows them.
 */
const showsToken = (notice: string) => /⟦U[0-9a-f]{4,6}⟧/.test(notice);

/**
 * Whether the notice in `text` stands there because of the project folder's
 * name: the host's date reminder names the folder, and is rewritten too.
 */
function tookForReminder(text: string): boolean {
	const reminder =
		/^<system-reminder>\nToday: [^\n]+\n<\/system-reminder>/.exec(text)?.[0];
	return (
		!!reminder &&
		piHoldsGlyphToken(reminder) &&
		!piHoldsGlyphToken(piWithoutGlyphNotice(text).slice(reminder.length))
	);
}

/**
 * The notice to expect behind a message of this request. Undefined when the
 * system prompt, a tool description or the host's date reminder took it, or
 * when the request holds none, for example because the message that took it was
 * removed from `payload` or the provider sends no tools. `held` is what the
 * provider holds already, for a request that continues a stored response and
 * does not repeat it.
 *
 * What the host sent as system prompt and tools is read from the request
 * itself: the host and other extensions can change both after the context
 * hook.
 */
export function piGlyphNoticeInMessages(
	payload: unknown,
	held?: readonly unknown[],
): string | undefined {
	const body = object(payload);
	if (!body) return undefined;
	for (const text of instructionTexts(
		held ? { ...body, input: undefined } : body,
	))
		if (piTookGlyphNotice(text)) return undefined;
	let found: string | undefined;
	for (const { notice, text } of notices(body)) {
		// The reminder of a continued request is predicted with the messages, and
		// takes the notice there when it comes first (piEncodeChainTail).
		if (!held && tookForReminder(text)) return undefined;
		if (showsToken(notice)) {
			found = notice;
			break;
		}
		// A later version may explain the tokens without showing one.
		if (!notice.includes("⟦E⟧")) found ??= notice;
	}
	if (found === undefined) return undefined;
	if (held)
		for (const { notice } of notices(held))
			if (showsToken(notice)) return undefined;
	return `${found}\n`;
}
