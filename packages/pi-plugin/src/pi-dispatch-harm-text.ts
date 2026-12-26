import {
	LKG_SNAPSHOT_ARRAY,
	LKG_SNAPSHOT_BOOLEAN,
	LKG_SNAPSHOT_NUMBER,
	LKG_SNAPSHOT_OBJECT,
	LKG_SNAPSHOT_STRING,
	type LkgContentField,
} from "@magic-context/core/hooks/magic-context/lkg-slot";
import { piCursorConversation } from "./pi-dispatch-cursor";
import { piWithoutGlyphNotice } from "./pi-dispatch-glyph";
import { piGoogleConversation } from "./pi-dispatch-google";
import { type PiKiroPlan, piKiroFirstUserBorder } from "./pi-dispatch-kiro";

type Fields = Record<string, unknown>;

export const PI_HARM_TOKENS_PER_IMAGE = 1_600;
export const PI_HARM_CHARS_PER_TOKEN = 4;

function object(value: unknown): Fields | undefined {
	return value !== null && typeof value === "object" && !Array.isArray(value)
		? (value as Fields)
		: undefined;
}

/** Use the conversation envelope, not the provider's instructions or tool catalog. */
export function piHarmConversation(
	payload: unknown,
	kiroPlan?: PiKiroPlan,
	firstPrepared?: string,
): unknown {
	const body = object(payload);
	const kiro = object(body?.conversationState);
	return (
		body?.messages ??
		body?.input ??
		piGoogleConversation(payload)?.contents ??
		(kiro?.currentMessage === undefined
			? undefined
			: kiroConversation(kiro, kiroPlan, firstPrepared)) ??
		piCursorConversation(payload)?.messages
	);
}

/** Kiro nests its tool catalog and protocol fields inside the user entry. */
function kiroConversation(
	state: Fields,
	plan: PiKiroPlan | undefined,
	firstPrepared: string | undefined,
): unknown[] {
	const history = Array.isArray(state.history) ? state.history : [];
	return [...history, state.currentMessage].flatMap<Fields>((value, index) => {
		const entry = object(value);
		const user = object(entry?.userInputMessage);
		if (user) {
			const content = user.content;
			const results = object(user.userInputMessageContext)?.toolResults;
			return [
				{
					content:
						index === 0 && typeof content === "string"
							? content.slice(
									piKiroFirstUserBorder(content, plan, firstPrepared),
								)
							: content,
					images: user.images,
					results: Array.isArray(results)
						? results.map((result) => object(result)?.content)
						: undefined,
				},
			];
		}
		const assistant = object(entry?.assistantResponseMessage);
		return assistant
			? [
					{
						content: assistant.content,
						calls: Array.isArray(assistant.toolUses)
							? assistant.toolUses.map((value) => {
									const call = object(value);
									return { name: call?.name, input: call?.input };
								})
							: undefined,
					},
				]
			: [];
	});
}

const OMIT_FIELD =
	/^(?:id|[a-zA-Z_]*_id|[a-zA-Z]*Id|blobId|type|role|media_type|mimeType|format|origin|system|systemInstruction|instructions|usage|cache_control|timestamp|stopReason|api|provider|model|metadata|contextSnapshot|image_url|video_url|audio_url|file_data|inlineData|inline_data|bytes)$/;
const IMAGE_TYPES = new Set(["image", "input_image", "image_url"]);
const MEDIA_TYPES = new Set([
	"audio",
	"video",
	"input_audio",
	"input_video",
	"document",
	"input_file",
]);
const DATA_FIELDS = new Set([
	"arguments",
	"args",
	"input",
	"parameters",
	"response",
	"json",
	"structuredContent",
]);
const OPAQUE_FIELD =
	/^(?:signature|(?:thought|thinking|text|reasoning)[Ss]ignature|(?:thought|thinking|text|reasoning)_signature|encrypted[Cc]ontent|encrypted_content|redactedContent|redacted_content|redactedThinking)$/;

export interface PiHarmTexts {
	texts: string[];
	chars: number;
	images: number;
	/** Positions of opaque values that must not contribute to size after JSON expansion. */
	opaque?: Set<number>;
}

export interface PiHarmPreparedRow {
	role?: string;
	timestamp?: number;
	/** The text blocks in order, for matching a dropped reply to its original. */
	visible: readonly string[];
	/** String references only; JSON stays in its original string until judgement. */
	values: PiHarmTexts;
	stored?: PiHarmTexts;
}

/** Keep opaque reasoning for the removed-text check, but not the token estimate. */
function pushText(into: PiHarmTexts, text: string, opaque = false): void {
	if (opaque) {
		into.opaque ??= new Set();
		into.opaque.add(into.texts.length);
	} else into.chars += text.length;
	into.texts.push(text);
}

function captureOpaque(into: PiHarmTexts, block: Fields): void {
	for (const key of Object.keys(block))
		if (OPAQUE_FIELD.test(key) && typeof block[key] === "string")
			pushText(into, block[key], true);
}

export function piHarmCapturePrepared(row: unknown): PiHarmPreparedRow {
	const record = object(row);
	const content = record?.content;
	const visible: string[] = [];
	const role = typeof record?.role === "string" ? record.role : undefined;
	// Common result and call rows need no general object walk. Their other
	// fields describe the host's tool execution, not the output sent to a model.
	const result = role === "toolResult";
	const stored = role === "assistant" ? record?.providerPayload : undefined;
	const assistant = role === "assistant" && !stored;
	let values: PiHarmTexts | undefined =
		result || assistant
			? { texts: result ? visible : [], chars: 0, images: 0 }
			: undefined;
	if (typeof content === "string") {
		visible.push(content);
		values = undefined;
	} else if (Array.isArray(content)) {
		for (const part of content) {
			const block = object(part);
			if (block?.type === "text" && typeof block.text === "string") {
				visible.push(block.text);
				if (values) {
					if (assistant) values.texts.push(block.text);
					values.chars += block.text.length;
					if (assistant) captureOpaque(values, block);
				}
			} else if (values && assistant && block?.type === "toolCall") {
				if (typeof block.name === "string") {
					values.texts.push(block.name);
					values.chars += block.name.length;
				}
				captureArguments(block.arguments, values);
				captureOpaque(values, block);
			} else {
				// Use the full reader for thinking, media and host-specific parts.
				values = undefined;
			}
		}
	} else values = undefined;
	return {
		role,
		timestamp:
			typeof record?.timestamp === "number" ? record.timestamp : undefined,
		visible,
		values: values ?? piHarmTexts(row, false, undefined, !!stored),
		stored: stored ? piHarmTexts(stored, false) : undefined,
	};
}

function captureArguments(value: unknown, into: PiHarmTexts, depth = 0): void {
	if (typeof value === "string") {
		into.texts.push(value);
		into.chars += value.length;
	} else if (value && typeof value === "object" && depth < 128) {
		for (const key of Object.keys(value))
			captureArguments((value as Fields)[key], into, depth + 1);
	}
}

export function piHarmReadPrepared(
	rows: readonly PiHarmPreparedRow[],
): PiHarmTexts {
	const result: PiHarmTexts = { texts: [], chars: 0, images: 0 };
	for (const { values, stored } of rows) {
		const expanded = piHarmTexts(values.texts, true, values.opaque);
		for (const text of expanded.texts) result.texts.push(text);
		let chars = expanded.chars;
		let images = values.images;
		if (stored) {
			const native = piHarmTexts(stored.texts, true, stored.opaque);
			for (const text of native.texts) result.texts.push(text);
			// The host can send either the visible reply or its stored provider
			// items. Count the larger representation, not both copies.
			const charsPerImage = PI_HARM_TOKENS_PER_IMAGE * PI_HARM_CHARS_PER_TOKEN;
			if (
				native.chars + stored.images * charsPerImage >
				chars + images * charsPerImage
			) {
				chars = native.chars;
				images = stored.images;
			}
		}
		result.chars += chars;
		result.images += images;
	}
	return result;
}

/** Walk values equally on both sides, including strings that are JSON containers. */
export function piHarmTexts(
	root: unknown,
	expandJson = true,
	opaqueRoot?: ReadonlySet<number>,
	omitStored = false,
): PiHarmTexts {
	const result: PiHarmTexts = { texts: [], chars: 0, images: 0 };
	const ancestors = new Set<object>();
	function walk(value: unknown, asData = false, opaque = false): void {
		if (typeof value === "string") {
			if (!value || value.startsWith("data:")) return;
			if (expandJson && /^\s*[{[]/.test(value)) {
				try {
					const parsed: unknown = JSON.parse(value);
					walk(parsed, true, opaque);
					return;
				} catch {
					// A text that merely starts like JSON is still text.
				}
			}
			pushText(result, value, opaque);
			return;
		}
		if (
			!value ||
			typeof value !== "object" ||
			ancestors.has(value) ||
			ArrayBuffer.isView(value)
		)
			return;
		ancestors.add(value);
		try {
			if (Array.isArray(value)) {
				if (value === root && opaqueRoot) {
					for (let index = 0; index < value.length; index++)
						walk(value[index], asData, opaqueRoot.has(index));
				} else for (const child of value) walk(child, asData, opaque);
				return;
			}
			const row = value as Fields;
			if (asData) {
				// An argument named "role" or "type" is user data, not a row header.
				for (const key of Object.keys(row)) walk(row[key], true, opaque);
				return;
			}
			if (row.role === "system" || row.role === "developer") return;
			const kind = typeof row.type === "string" ? row.type : "";
			const inline = object(row.inlineData ?? row.inline_data);
			if (
				IMAGE_TYPES.has(kind) ||
				row.image !== undefined ||
				row.image_url !== undefined ||
				(typeof row.format === "string" &&
					/^(jpeg|png|gif|webp)$/.test(row.format) &&
					row.source !== undefined) ||
				String(inline?.mimeType ?? inline?.mime_type).startsWith("image/")
			) {
				result.images++;
				return;
			}
			if (MEDIA_TYPES.has(kind)) return;
			for (const key of Object.keys(row)) {
				if (
					OMIT_FIELD.test(key) ||
					(omitStored && row === root && key === "providerPayload")
				)
					continue;
				try {
					walk(
						row[key],
						DATA_FIELDS.has(key) && !(row === root && key === "input"),
						opaque ||
							OPAQUE_FIELD.test(key) ||
							(key === "data" &&
								(kind === "redactedThinking" || kind === "redacted_thinking")),
					);
				} catch {
					// An unreadable field need not hide the rest of the conversation.
				}
			}
		} finally {
			ancestors.delete(value);
		}
	}
	walk(root);
	return result;
}

/** Decode the already-captured field stream without copying the input's texts. */
export function piHarmSnapshot(fields: readonly LkgContentField[]): unknown {
	let cursor = 0;
	function read(): unknown {
		const kind = fields[cursor++];
		if (
			kind === LKG_SNAPSHOT_STRING ||
			kind === LKG_SNAPSHOT_NUMBER ||
			kind === LKG_SNAPSHOT_BOOLEAN
		)
			return fields[cursor++];
		if (kind === LKG_SNAPSHOT_ARRAY) {
			const count = fields[cursor++] as number;
			const children: unknown[] = [];
			for (let index = 0; index < count; index++) children.push(read());
			return children;
		}
		if (kind === LKG_SNAPSHOT_OBJECT) {
			const count = fields[cursor++] as number;
			const children: Fields = Object.create(null);
			for (let index = 0; index < count; index++) {
				cursor++; // Each object member starts with the key marker.
				const key = fields[cursor++] as string;
				children[key] = read();
			}
			return children;
		}
		return undefined;
	}
	return read();
}

/** Decode the host's icon tokens before comparing; an escaped token is literal. */
export function piHarmLetters(text: string): string {
	let value = piWithoutGlyphNotice(text);
	if (value.includes("⟦"))
		value = value.replace(
			/⟦(?:(E)\u27E7(U[0-9a-f]{4,6}|E)\u27E7|U([0-9a-f]{4,6})\u27E7)/gi,
			(
				token,
				escaped: string | undefined,
				literal: string | undefined,
				hex: string | undefined,
			) => {
				if (escaped) return literal ?? token;
				const code = Number.parseInt(hex ?? "", 16);
				return (code >= 0xe000 && code <= 0xf8ff) ||
					(code >= 0xf0000 && code <= 0xffffd) ||
					(code >= 0x100000 && code <= 0x10fffd)
					? ""
					: token;
			},
		);
	if (!/[^A-Za-z0-9]/.test(value)) return value;
	// biome-ignore lint/suspicious/noControlCharactersInRegex: The complete ASCII range makes the ASCII and Unicode branches equivalent.
	return /[^\x00-\x7f]/.test(value)
		? value.replace(/[^\p{L}\p{N}]+/gu, "")
		: value.replace(/[^A-Za-z0-9]+/g, "");
}
