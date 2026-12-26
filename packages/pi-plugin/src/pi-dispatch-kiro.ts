import {
	PI_HISTORY_ORIGIN,
	piOmpMentionedMedia,
} from "./pi-dispatch-agent-history";
import type { PiChatHistoryModel } from "./pi-dispatch-chat-history";
import { piGlyphNoticeBehind } from "./pi-dispatch-glyph";
import {
	matchPiKiroText,
	type PiKiroTextFailure,
	type PiKiroToken,
	piKiroLayoutFree,
} from "./pi-dispatch-kiro-text";
import {
	PI_OMP_STEERING_TEMPLATE,
	piOmpSkillRichText,
} from "./pi-dispatch-omp-user";
import { PI_OMP_RICH_TEXT_SINCE } from "./pi-dispatch-rich-text-row";
import { ompVersionBefore } from "./pi-harness-kind";
import {
	flattenPiRichText,
	piPlainRichTextPartText,
	piUserRowFromRichText,
} from "./rich-text-parts-pi";

/*
 * Oh My Pi's Kiro request (api "kiro-api"), which exists from 18.22.2 on. Its
 * converter is @oh-my-pi/pi-ai src/providers/kiro/transform.ts; line numbers
 * below are from 19.8.6 (byte-identical in 19.6.0 to 19.8.8). It turns the
 * conversation into strictly alternating user and assistant entries:
 *
 * - toTurns (:198) puts neighbouring user messages and tool results into one
 *   user entry and joins neighbouring assistants. Thinking is not sent, and an
 *   assistant with no text and no call is left out.
 * - userContent (:262) joins the texts of one entry with a blank line, puts
 *   the system prompt in front of the first entry, and uses fixed fillers for
 *   an entry without text.
 * - encodeResults (:250) moves results into the next user entry in result
 *   order. Results can be shortened (:137, :150), so only their id, order,
 *   status and presence are compared, not their text.
 * - Images travel only with the last user entry (:298); a historical image is
 *   left out, with a filler when the entry has no text.
 * - A tool the history used but the request no longer declares gets a
 *   placeholder declaration (:309).
 *
 * Differences between versions: up to 19.3.0 the joining step reformats the
 * joined text (see piKiroLayoutFree); up to 19.5.1 audio and video blocks are
 * skipped instead of becoming a note or preview image. The other changes
 * concern reasoning options only.
 */

type Fields = Record<string, unknown>;

interface KiroUser {
	content: string;
	images: number;
	results: { id: string; status: string; text: string }[];
}
interface KiroAssistant {
	content: string;
	calls: { id: string; name: string }[];
}
type KiroEntry =
	| ({ role: "user" } & KiroUser)
	| ({ role: "assistant" } & KiroAssistant);

export interface PiKiroRequest {
	entries: KiroEntry[];
	/** The request without the values the host makes anew for the same turn. */
	identity: Fields;
}

function object(value: unknown): Fields | undefined {
	return value && typeof value === "object" && !Array.isArray(value)
		? (value as Fields)
		: undefined;
}

/** Thrown while reading; its message names a place in the payload, never a value. */
class Unreadable extends Error {}

/** The object at `place`, holding `required` and nothing beyond `optional`. */
function fields(
	value: unknown,
	place: string,
	required: readonly string[],
	optional: readonly string[] = [],
): Fields {
	const record = object(value);
	if (!record) throw new Unreadable(`${place} is not an object`);
	for (const key of required)
		if (record[key] === undefined)
			throw new Unreadable(`${place} has no ${key}`);
	for (const key of Object.keys(record))
		if (
			record[key] !== undefined &&
			!required.includes(key) &&
			!optional.includes(key)
		)
			throw new Unreadable(`${place} has an unknown field`);
	return record;
}

function text(value: unknown, place: string, allowed?: readonly string[]) {
	if (typeof value !== "string") throw new Unreadable(`${place} is not text`);
	if (allowed && !allowed.includes(value))
		throw new Unreadable(`${place} has an unknown value`);
	return value;
}

function list(value: unknown, place: string): unknown[] {
	if (value === undefined) return [];
	if (!Array.isArray(value)) throw new Unreadable(`${place} is not a list`);
	return value;
}

function readUser(value: unknown, place: string, current: boolean): KiroEntry {
	const user = fields(
		value,
		place,
		["content", "modelId", "origin"],
		["userInputMessageContext", ...(current ? ["images"] : [])],
	);
	text(user.modelId, `${place}.modelId`);
	text(user.origin, `${place}.origin`, ["KIRO_CLI"]);
	const images = list(user.images, `${place}.images`);
	images.forEach((image, index) => {
		const at = `${place}.images[${index}]`;
		const block = fields(image, at, ["format", "source"]);
		text(block.format, `${at}.format`, ["jpeg", "png", "gif", "webp"]);
		const source = fields(block.source, `${at}.source`, ["bytes"]);
		text(source.bytes, `${at}.source.bytes`);
	});
	const context =
		user.userInputMessageContext === undefined
			? {}
			: fields(
					user.userInputMessageContext,
					`${place}.userInputMessageContext`,
					[],
					["toolResults", ...(current ? ["tools"] : [])],
				);
	list(context.tools, `${place}.tools`).forEach((tool, index) => {
		const at = `${place}.tools[${index}]`;
		const spec = fields(
			fields(tool, at, ["toolSpecification"]).toolSpecification,
			at,
			["name", "description", "inputSchema"],
		);
		text(spec.name, `${at}.name`);
		text(spec.description, `${at}.description`);
		fields(spec.inputSchema, `${at}.inputSchema`, ["json"]);
	});
	return {
		role: "user",
		content: text(user.content, `${place}.content`),
		images: images.length,
		results: list(context.toolResults, `${place}.toolResults`).map(
			(value, index) => {
				const at = `${place}.toolResults[${index}]`;
				const result = fields(value, at, ["content", "status", "toolUseId"]);
				const parts = list(result.content, `${at}.content`);
				if (parts.length !== 1)
					throw new Unreadable(`${at}.content has not exactly one part`);
				const part = fields(parts[0], `${at}.content[0]`, ["text"]);
				return {
					id: text(result.toolUseId, `${at}.toolUseId`),
					status: text(result.status, `${at}.status`, ["success", "error"]),
					text: text(part.text, `${at}.content[0].text`),
				};
			},
		),
	};
}

function readAssistant(value: unknown, place: string): KiroEntry {
	const assistant = fields(value, place, ["content"], ["toolUses"]);
	return {
		role: "assistant",
		content: text(assistant.content, `${place}.content`),
		calls: list(assistant.toolUses, `${place}.toolUses`).map((value, index) => {
			const at = `${place}.toolUses[${index}]`;
			const call = fields(value, at, ["name", "toolUseId", "input"]);
			if (!object(call.input)) throw new Unreadable(`${at}.input is no object`);
			return {
				id: text(call.toolUseId, `${at}.toolUseId`),
				name: text(call.name, `${at}.name`),
			};
		}),
	};
}

/** Read a whole Kiro request, or say which part is unknown. Never changes it. */
export function readPiKiroRequest(
	payload: unknown,
): PiKiroRequest | { unreadable: string } {
	try {
		const body = fields(
			payload,
			"request",
			["agentMode", "conversationState"],
			["profileArn", "additionalModelRequestFields"],
		);
		text(body.agentMode, "agentMode", ["vibe"]);
		const state = fields(
			body.conversationState,
			"conversationState",
			["chatTriggerType", "agentTaskType", "conversationId", "currentMessage"],
			["history"],
		);
		text(state.chatTriggerType, "chatTriggerType", ["MANUAL"]);
		text(state.agentTaskType, "agentTaskType", ["vibe"]);
		text(state.conversationId, "conversationId");
		const entries = list(state.history, "history").map((value, index) => {
			const place = `history[${index}]`;
			const entry = fields(
				value,
				place,
				[],
				["userInputMessage", "assistantResponseMessage"],
			);
			const user = entry.userInputMessage;
			const assistant = entry.assistantResponseMessage;
			if ((user === undefined) === (assistant === undefined))
				throw new Unreadable(`${place} is not exactly one message`);
			return user !== undefined
				? readUser(user, `${place}.userInputMessage`, false)
				: readAssistant(assistant, `${place}.assistantResponseMessage`);
		});
		const current = fields(state.currentMessage, "currentMessage", [
			"userInputMessage",
		]);
		entries.push(
			readUser(
				current.userInputMessage,
				"currentMessage.userInputMessage",
				true,
			),
		);
		// The host makes conversationId when it has no session id, and takes
		// profileArn from the account that sends the request, which can change
		// when it repeats a request with another account. Everything else must
		// be the same on a repeat.
		const { conversationId: _id, ...conversationState } = state;
		const { profileArn: _account, ...request } = body;
		return { entries, identity: { ...request, conversationState } };
	} catch (error) {
		return {
			unreadable:
				error instanceof Unreadable ? error.message : "request is unreadable",
		};
	}
}

/** Whether the first user entry, which holds the prepared head, has the marker. */
export function piKiroHasManagedSignature(
	payload: unknown,
	signature: string,
): boolean {
	const request = readPiKiroRequest(payload);
	if ("unreadable" in request) return false;
	const head = request.entries[0];
	return head.role === "user" && head.content.includes(signature);
}

/**
 * A message the host sends or leaves out by a rule that depends on its model
 * catalogue. The value is what the models' names and the version suggest.
 */
interface Uncertain {
	uncertain?: "sent" | "left out";
}
interface PlannedUser extends Uncertain {
	role: "user";
	tokens: PiKiroToken[];
	/** Images of the user messages; results count their own. */
	images: number;
	/** Whether a user message has text that is only whitespace. */
	blank: boolean;
	results: {
		id: string | undefined;
		images: number;
		status?: string;
		/** Set for a result that must not have become the host's stand-in. */
		real: boolean;
	}[];
}
interface PlannedAssistant extends Uncertain {
	role: "assistant";
	tokens: PiKiroToken[];
	calls: { id: string | undefined; name: string }[];
}

/** What this pass expects of the Kiro request, or why it cannot say. */
export type PiKiroPlan =
	| {
			/** One entry for each message; alternating() joins them. */
			entries: readonly (PlannedUser | PlannedAssistant)[];
			layoutFree: boolean;
	  }
	| { unmodeled: string };

class Unmodeled extends Error {}

const SYSTEM_NOTICE = {
	open: "<system-notice>",
	close: "</system-notice>",
} as const;
const STEERING_HEAD = PI_OMP_STEERING_TEMPLATE.slice(
	0,
	PI_OMP_STEERING_TEMPLATE.indexOf("{{message}}"),
);
const HOST_NOTICE_TYPES = new Set(["live-delegation", "live-ended"]);
const CONTINUATION = "Please proceed with the task.";
const HISTORICAL_IMAGE = "(image omitted from history)";
// What Oh My Pi can put in place of an image after the context hook: sdk.ts
// convertToLlmWithBlockImages, provider-image-budget.ts, image-loading.ts,
// blob-ref.ts, vision-guard.ts and, for a text-only model, a description
// (image-vision-fallback.ts formatImageBlock).
const IMAGE_NOTE =
	/\[\s*(?:\d+\s*)?images?\s*omitted\s*:[^\]]*\]|Image\s*reading\s*is\s*disabled\s*\./y;
export const PI_OMP_IMAGE_NOTE =
	/\[(?:\d+ )?images? omitted: |Image reading is disabled\.|<image path="/;
// vision-guard.ts flattenFallbackMediaBlocks, used by the converter from 19.6.0
// on. Before that it sends nothing for audio and video.
export const PI_OMP_MEDIA_NOTE = /\[\s*(?:audio|video)\s*omitted\s*:[^\]]*\]/y;
const MEDIA_FALLBACK_SINCE = [19, 6, 0] as const;
const IMAGE_SLOT: PiKiroToken = {
	any: [
		[],
		[{ pattern: IMAGE_NOTE }],
		[{ open: "<image path=", close: "</image>" }],
	],
};
// formatOutputNotice (tools/output-meta-format.ts) starts its parts like this.
const OUTPUT_NOTICE =
	/\[(?:Showing|Full\s*output\s*was|\d+\s*(?:matches|results)\s*limit|Some\s*lines\s*truncated)[^\]]*\]/y;
const HIDDEN_SECRET_REFERENCE =
	/\$\$(?:[A-Z0-9]+_)?[A-Z0-9]{4,}(?::[ULCM])?\$\$/y;

const kiroOwnTokens = (value: string): PiKiroToken[] => {
	// The converter sends well-formed text only (textOf, :117).
	const wellFormed = value.replace(
		/[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/g,
		"\uFFFD",
	);
	return wellFormed.trim() ? [{ own: wellFormed }] : [];
};

/** How many images the converter finds in `content` (its imagesOf). */
function imageCount(
	content: readonly unknown[],
	ompHostVersion: string | undefined,
): number {
	const previews = !ompVersionBefore(ompHostVersion, MEDIA_FALLBACK_SINCE);
	return content.map(object).filter(
		(block) =>
			block?.type === "image" ||
			// A video travels as its preview image.
			(previews && block?.type === "video" && object(block.preview)),
	).length;
}

interface UserContent {
	tokens: PiKiroToken[];
	images: number;
	blank?: boolean;
}

/** The text and media blocks of one message. */
export function piOmpContentTokens(
	content: unknown,
	ompHostVersion: string | undefined,
): UserContent {
	if (typeof content === "string")
		return piOmpContentTokens(
			[{ type: "text", text: content }],
			ompHostVersion,
		);
	if (!Array.isArray(content)) throw new Unmodeled("message content");
	const fallback = !ompVersionBefore(ompHostVersion, MEDIA_FALLBACK_SINCE);
	const tokens: PiKiroToken[] = [];
	let blank = false;
	for (const value of content) {
		const block = object(value);
		if (block?.type === "text" && typeof block.text === "string") {
			blank ||= block.text !== "" && !block.text.trim();
			tokens.push(...kiroOwnTokens(block.text));
		} else if (block?.type === "image") tokens.push(IMAGE_SLOT);
		else if (block?.type === "audio" || block?.type === "video") {
			if (!fallback) continue;
			tokens.push(
				object(block.preview) ? IMAGE_SLOT : { pattern: PI_OMP_MEDIA_NOTE },
			);
		} else throw new Unmodeled("content block");
	}
	return { tokens, images: imageCount(content, ompHostVersion), blank };
}

/** richTextToLlmText (pi-coding-agent src/atoms/format.ts), from 19.4.2 on. */
function richTokens(richText: unknown): PiKiroToken[] {
	const tokens: PiKiroToken[] = [];
	let run = "";
	const flush = () => {
		tokens.push(...kiroOwnTokens(run));
		run = "";
	};
	for (const part of flattenPiRichText(richText)) {
		const plain = piPlainRichTextPartText(part);
		if (plain !== undefined) {
			run += plain;
			continue;
		}
		flush();
		const node = part as Fields;
		const element = (tag: string): PiKiroToken => {
			const number = Number(node.ref ?? node.n);
			if (!Number.isSafeInteger(number)) throw new Unmodeled("attachment");
			return { pattern: new RegExp(`<${tag} id="${number}"[^>]*/>`, "y") };
		};
		if (node.type === "image") tokens.push(element("IMG"));
		else if (node.type === "video") tokens.push(element("VID"));
		else if (node.type === "audio") tokens.push(element("AUD"));
		else if (node.type === "model") tokens.push({ pattern: /<MDL[^>]*\/>/y });
		else if (node.type === "secret")
			// A named secret's token, its plain mention, or nothing when the host
			// no longer knows it.
			tokens.push({
				any: [
					[{ pattern: HIDDEN_SECRET_REFERENCE }],
					...(typeof node.id === "string" && node.id
						? [[{ literal: `@s:${node.id}` }]]
						: []),
					[],
				],
			});
		else if (node.type === "paste") {
			const inner = richTokens(node.content);
			tokens.push(
				...(node.wrapped
					? [
							{ literal: `<ATT id="${String(node.ref ?? node.n)}">` },
							...inner,
							{ literal: "</ATT>" },
						]
					: inner),
			);
		} else throw new Unmodeled("rich-text part");
	}
	flush();
	return tokens;
}

function summaryTokens(message: Fields): PiKiroToken[] {
	// agent-core src/compaction/prompts/*-summary-context.md, same in 18.22.2,
	// 19.4.2 and 19.8.8.
	if (message.role === "branchSummary")
		return [
			{ literal: "Branch-return summary:" },
			{ open: "<summary>", close: "</summary>" },
		];
	return message.method === "handoff"
		? [{ open: "Context replaced.", close: "</handoff>" }]
		: [{ open: "Prior model work/tool state available.", close: "</summary>" }];
}

/** bashExecutionToText and pythonExecutionToText (session/messages.ts). */
function executionTokens(message: Fields): PiKiroToken[] {
	const output = typeof message.output === "string" ? message.output : "";
	const python = message.role === "pythonExecution";
	const head = python
		? `Ran Python:\n\`\`\`python\n${String(message.code)}\n\`\`\`\n`
		: `Ran \`${String(message.command)}\`\n`;
	const body = output
		? `${python ? "Output:\n" : ""}\`\`\`\n${output}\n\`\`\``
		: "(no output)";
	const tokens = kiroOwnTokens(head + body);
	const code = message.exitCode;
	if (message.cancelled)
		tokens.push({
			literal: python ? "(execution cancelled)" : "(command cancelled)",
		});
	else if (code !== null && code !== undefined && code !== 0)
		tokens.push(
			python
				? { literal: `Execution failed with code ${code}` }
				: {
						// 18.22.2 and 19.8.8 word it differently.
						any: [
							[{ literal: `Command exited with code ${code}` }],
							[{ literal: `[exit code ${code}]` }],
						],
					},
		);
	if (object(message.meta))
		tokens.push({ any: [[{ pattern: OUTPUT_NOTICE }], []] });
	return tokens;
}

/** One prepared non-assistant message as the host's convertToLlm sends it. */
export function piOmpUserTokens(
	message: Fields,
	staleResult: boolean,
	ompHostVersion: string | undefined,
): UserContent {
	const origin = object(Reflect.get(message, PI_HISTORY_ORIGIN)) ?? message;
	// Stands behind the whole text of the message and in front of its media.
	const notice = piGlyphNoticeBehind(message);
	const glyphNotice: PiKiroToken[] =
		notice === undefined ? [] : [{ literal: notice }];
	if (staleResult) {
		// transformMessages turns a result without its call into this user row.
		const head = /^<stale-tool-result [^\n]*>/.exec(String(message.content));
		return {
			tokens: [
				{
					open: head?.[0] ?? "<stale-tool-result ",
					close: "</stale-tool-result>",
				},
			],
			images: 0,
		};
	}
	if (origin.role === "fileMention" && Array.isArray(origin.files)) {
		const files = origin.files.map(object);
		const media = piOmpContentTokens(
			files.flatMap((file) => piOmpMentionedMedia(file, ompHostVersion)),
			ompHostVersion,
		);
		return {
			tokens: [
				...files.map((file) => ({
					open: `<file path="${String(file?.path)}">`,
					close: "</file>",
				})),
				...glyphNotice,
				...media.tokens,
			],
			images: media.images,
		};
	}
	if (origin.role === "compactionSummary" || origin.role === "branchSummary") {
		if (origin.blocks !== undefined || origin.retainedPrompts !== undefined)
			return piOmpContentTokens(
				[
					{ type: "text", text: origin.summary },
					...(Array.isArray(origin.retainedPrompts)
						? origin.retainedPrompts
						: []),
					...(Array.isArray(origin.blocks) ? origin.blocks : []),
				],
				ompHostVersion,
			);
		const images = piOmpContentTokens(
			Array.isArray(origin.images) ? origin.images : [],
			ompHostVersion,
		);
		return {
			tokens: [...summaryTokens(origin), ...glyphNotice, ...images.tokens],
			images: images.images,
		};
	}
	if (origin.role === "bashExecution" || origin.role === "pythonExecution") {
		const images = piOmpContentTokens(
			Array.isArray(origin.images) ? origin.images : [],
			ompHostVersion,
		);
		return {
			tokens: [...executionTokens(origin), ...glyphNotice, ...images.tokens],
			images: images.images,
		};
	}
	const content = message.content;
	const first = Array.isArray(content) ? object(content[0])?.text : content;
	const media = () =>
		piOmpContentTokens(
			Array.isArray(content)
				? content.filter((value) => object(value)?.type !== "text")
				: [],
			ompHostVersion,
		);
	// piOmpUserHistory already wrapped a steered text in the notice.
	const steered = typeof first === "string" && first.startsWith(STEERING_HEAD);
	if (
		piUserRowFromRichText(message) &&
		!ompVersionBefore(ompHostVersion, PI_OMP_RICH_TEXT_SINCE)
	) {
		// The host builds the text from `richText` and appends the media blocks.
		const blocks = media();
		const texts = richTokens(message.richText);
		return {
			tokens: [
				...((steered || message.steering === true) && texts.length
					? [SYSTEM_NOTICE]
					: []),
				...texts,
				...glyphNotice,
				...blocks.tokens,
			],
			images: blocks.images,
		};
	}
	const hostNotice =
		typeof origin.customType === "string" &&
		HOST_NOTICE_TYPES.has(origin.customType) &&
		typeof first === "string" &&
		first.startsWith(SYSTEM_NOTICE.open);
	if (steered || hostNotice) {
		// The notice is host wording; the text behind it is ours.
		const end = (first as string).indexOf(SYSTEM_NOTICE.close);
		const blocks = media();
		return {
			tokens: [
				SYSTEM_NOTICE,
				...kiroOwnTokens(
					(first as string).slice(end + SYSTEM_NOTICE.close.length),
				),
				...blocks.tokens,
			],
			images: blocks.images,
		};
	}
	// piAgentHistory turned the role of these messages into "user" already.
	const userCustom =
		typeof origin.customType === "string" && origin.attribution === "user";
	const rich =
		userCustom &&
		origin.role === "custom" &&
		origin.customType === "skill-prompt"
			? piOmpSkillRichText(origin, ompHostVersion)
			: undefined;
	if (rich) {
		const blocks = media();
		return {
			tokens: [
				{ any: [[], [SYSTEM_NOTICE]] },
				...richTokens(rich),
				...glyphNotice,
				...blocks.tokens,
			],
			images: blocks.images,
		};
	}
	const body = piOmpContentTokens(
		userCustom ? origin.content : content,
		ompHostVersion,
	);
	if (glyphNotice.length && Array.isArray(origin.content)) {
		// The host joins the texts of such a message into one.
		const isText = (value: unknown) => object(value)?.type === "text";
		body.tokens = [
			...piOmpContentTokens(origin.content.filter(isText), ompHostVersion)
				.tokens,
			...glyphNotice,
			...piOmpContentTokens(
				origin.content.filter((value) => !isText(value)),
				ompHostVersion,
			).tokens,
		];
	} else body.tokens.push(...glyphNotice);
	return {
		// The host wraps some of these in a notice when they interrupt work.
		tokens: userCustom
			? [{ any: [[], [SYSTEM_NOTICE]] }, ...body.tokens]
			: body.tokens,
		images: body.images,
		blank: body.blank,
	};
}

const CLAUDE = /claude/i;
const THINKING_OPEN = /<think(?:ing)?>|```thinking/y;
const THINKING_CLOSE = /<\/think(?:ing)?>|```/y;

/** Another model's thinking: left out, bare, or in the receiving model's delimiters. */
function foreignThinking(value: string): PiKiroToken {
	const inner = kiroOwnTokens(value);
	return {
		any: [
			[],
			inner,
			[{ pattern: THINKING_OPEN }, ...inner, { pattern: THINKING_CLOSE }],
		],
	};
}

/** Reasoning another model wrote into its text is split off for Claude. */
function foreignText(value: string): PiKiroToken[] {
	const split: PiKiroToken[] = [];
	let rest = value;
	for (
		let match = /^\s*<(think(?:ing)?)>([\s\S]*?)<\/\1>/.exec(rest);
		match;
		match = /^\s*<(think(?:ing)?)>([\s\S]*?)<\/\1>/.exec(rest)
	) {
		split.push(foreignThinking(match[2]));
		rest = rest.slice(match[0].length);
	}
	return split.length
		? [{ any: [kiroOwnTokens(value), [...split, ...kiroOwnTokens(rest)]] }]
		: kiroOwnTokens(value);
}

/**
 * Plan the Kiro request of the prepared history.
 *
 * `messages` are the prepared messages after the host's tool-call window pass
 * (projectMissingToolResults), and `ids` gives the wire ids and names of the
 * message at an index. `isStaleResult` marks the user rows that pass made from
 * results without a call.
 */
export function piKiroPlan(
	messages: readonly unknown[],
	model: PiChatHistoryModel,
	ompHostVersion: string | undefined,
	ids: (index: number) =>
		| {
				calls: readonly (string | undefined)[];
				names: readonly string[];
				result?: string;
		  }
		| undefined,
	isStaleResult: (message: object) => boolean,
): PiKiroPlan {
	const entries: (PlannedUser | PlannedAssistant)[] = [];
	const claude = CLAUDE.test(model.id ?? "");
	const thinkingRow = (message: Fields, index: number) =>
		// transform-messages.ts:1417: Claude's thinking is not sent to Claude.
		// session/messages.ts convertMessageAt: thinking that a quote of it
		// follows is not sent either.
		(claude && CLAUDE.test(String(message.model))) ||
		object(messages[index + 1])?.customType === "interrupted-thinking"
			? "left out"
			: "sent";
	try {
		for (const [index, value] of messages.entries()) {
			const message = object(value);
			if (!message) throw new Unmodeled("message");
			if (message.role === "toolResult") {
				const content = Array.isArray(message.content) ? message.content : [];
				const joined = content
					.map(object)
					.flatMap((part) => (part?.type === "text" ? [part.text] : []))
					.join("")
					.trim();
				// A collapsed result is left out by the host, which then answers
				// the call with its own stand-in.
				const kept = message.collapsedAt === undefined;
				entries.push({
					role: "user",
					tokens: [],
					images: 0,
					blank: false,
					results: [
						{
							id: ids(index)?.result,
							images: imageCount(content, ompHostVersion),
							...(kept
								? { status: message.isError ? "error" : "success" }
								: {}),
							real: kept && !HOST_STAND_INS.has(joined),
						},
					],
				});
				continue;
			}
			if (message.role !== "assistant") {
				if (
					(message.role === "bashExecution" ||
						message.role === "pythonExecution") &&
					message.excludeFromContext === true
				)
					continue;
				if (message.role === "system" || typeof message.role !== "string")
					throw new Unmodeled("message role");
				entries.push({
					role: "user",
					blank: false,
					...piOmpUserTokens(message, isStaleResult(message), ompHostVersion),
					results: [],
					// session/messages.ts convertMessageAt, from 19.2.0: a quote of
					// interrupted thinking goes only to models that may read it.
					...(message.customType === "interrupted-thinking"
						? {
								uncertain:
									claude && !ompVersionBefore(ompHostVersion, [19, 2, 0])
										? "left out"
										: "sent",
							}
						: {}),
				});
				continue;
			}
			// filterProviderReplayMessages (agent-core src/replay-policy.ts) drops
			// a turn the provider refused.
			const stop = object(message.stopDetails)?.type;
			if (
				message.stopReason === "error" &&
				(stop === "refusal" || stop === "sensitive")
			)
				continue;
			if (!Array.isArray(message.content))
				throw new Unmodeled("assistant content");
			const foreign = !(
				message.provider === model.provider &&
				message.api === model.api &&
				message.model === model.id
			);
			const tokens: PiKiroToken[] = [];
			let visible = false;
			let thinking = false;
			for (const part of message.content) {
				const block = object(part);
				if (block?.type === "text" && typeof block.text === "string") {
					visible ||= block.text !== "";
					tokens.push(
						...(foreign ? foreignText(block.text) : kiroOwnTokens(block.text)),
					);
				} else if (
					foreign &&
					block?.type === "thinking" &&
					typeof block.thinking === "string" &&
					block.thinking.trim()
				) {
					thinking = true;
					tokens.push(foreignThinking(block.thinking));
				}
			}
			const named = ids(index);
			const calls = (named?.calls ?? []).map((id, call) => ({
				id,
				name: named?.names[call] ?? "",
			}));
			const sent = visible || calls.length > 0;
			if (!sent && !thinking) continue;
			entries.push({
				role: "assistant",
				tokens,
				calls,
				...(sent ? {} : { uncertain: thinkingRow(message, index) }),
			});
		}
	} catch (error) {
		if (error instanceof Unmodeled) return { unmodeled: error.message };
		throw error;
	}
	return {
		entries,
		// prompt.render reformats the joined text up to 19.3.0; see
		// piOmpRenderNotice for the two engines.
		layoutFree: ompVersionBefore(ompHostVersion, [19, 4, 0]),
	};
}

/** transform-messages.ts writes these for a call that has no result. */
const HOST_STAND_INS = new Set(["No result provided", "aborted"]);

/** Join what the converter joins, with the uncertain messages to `keep`. */
function alternating(
	planned: readonly (PlannedUser | PlannedAssistant)[],
	keep: (uncertain: "sent" | "left out") => boolean,
): (PlannedUser | PlannedAssistant)[] {
	const user = (): PlannedUser => ({
		role: "user",
		tokens: [{ hostRows: true }],
		images: 0,
		blank: false,
		results: [],
	});
	// The converter always opens and closes on a user entry.
	const entries: (PlannedUser | PlannedAssistant)[] = [user()];
	for (const entry of planned) {
		if (entry.uncertain && !keep(entry.uncertain)) continue;
		let last = entries[entries.length - 1];
		if (last.role !== entry.role) {
			last =
				entry.role === "user"
					? user()
					: { role: "assistant", tokens: [], calls: [] };
			entries.push(last);
		}
		if (entry.role === "assistant") {
			last.tokens.push(...entry.tokens);
			(last as PlannedAssistant).calls.push(...entry.calls);
		} else {
			if (entry.tokens.length)
				last.tokens.push(...entry.tokens, { hostRows: true });
			(last as PlannedUser).images += entry.images;
			(last as PlannedUser).blank ||= entry.blank;
			(last as PlannedUser).results.push(...entry.results);
		}
	}
	if (entries[entries.length - 1].role !== "user") entries.push(user());
	return entries;
}

function mismatch(
	index: number,
	planned: readonly (PlannedUser | PlannedAssistant)[],
	actual: readonly KiroEntry[],
	comparison: string,
	part: string,
	detail: string,
): string {
	const expectedEntry = planned[index] as
		| PlannedUser
		| PlannedAssistant
		| undefined;
	const actualEntry = actual[index] as KiroEntry | undefined;
	const calls = (
		entry: PlannedUser | PlannedAssistant | KiroEntry | undefined,
	) => (entry?.role === "assistant" ? entry.calls.length : 0);
	const results = (
		entry: PlannedUser | PlannedAssistant | KiroEntry | undefined,
	) => (entry?.role === "user" ? entry.results.length : 0);
	return `row=${index} expectedRows=${planned.length} actualRows=${actual.length} expectedRole=${expectedEntry?.role ?? "missing"} actualRole=${actualEntry?.role ?? "missing"} expectedCalls=${calls(expectedEntry)} actualCalls=${calls(actualEntry)} expectedResults=${results(expectedEntry)} actualResults=${results(actualEntry)} comparison=${comparison}; Kiro ${part}: ${detail}`;
}

function textDetail(failure: PiKiroTextFailure): string {
	return `${failure.kind} at=${failure.at} length=${failure.length}`;
}

/**
 * Whether `content` is what the converter writes for a user entry without any
 * text (userContent, :262): a note when a historical message had an image,
 * nothing when the entry has tool results, and otherwise a request to go on.
 * It writes them alone, never next to a text or a host row. The first entry is
 * not judged here, because the system prompt stands in front of its text.
 */
function fillsKiroEntry(
	content: string,
	expected: PlannedUser,
	last: boolean,
): boolean {
	const texts = expected.tokens.some(
		(token) => !("any" in token || "hostRows" in token),
	);
	if (texts) return false;
	const filler =
		!last && expected.images && !expected.blank
			? HISTORICAL_IMAGE
			: expected.results.length
				? ""
				: CONTINUATION;
	return content.trim() === filler;
}

function compareKiroEntries(
	planned: readonly (PlannedUser | PlannedAssistant)[],
	actual: readonly KiroEntry[],
	layoutFree: boolean,
	onHostArea?: (text: string) => void,
): string | undefined {
	const secrets = new Map<string, string>();
	const refuse = (
		index: number,
		comparison: string,
		part: string,
		detail: string,
	) => mismatch(index, planned, actual, comparison, part, detail);
	for (
		let index = 0;
		index < Math.min(planned.length, actual.length);
		index++
	) {
		const expected = planned[index];
		const entry = actual[index];
		if (expected.role === "assistant") {
			if (entry.role !== "assistant")
				return refuse(index, "role", "entry", "assistant expected");
			const failure = matchPiKiroText(entry.content, expected.tokens, {
				hostArea: false,
				layoutFree: false,
				secrets,
			});
			if (failure)
				return refuse(
					index,
					"assistant text",
					"assistant text",
					textDetail(failure),
				);
			if (entry.calls.length !== expected.calls.length)
				return refuse(index, "call count", "tool calls", "count differs");
			for (const [call, { id, name }] of expected.calls.entries()) {
				if (id === undefined || entry.calls[call].id !== id)
					return refuse(index, "call id", "tool calls", `call=${call}`);
				if (entry.calls[call].name !== name)
					return refuse(index, "name", "tool calls", `call=${call}`);
			}
			continue;
		}
		if (entry.role !== "user")
			return refuse(index, "role", "entry", "user expected");
		if (entry.results.length !== expected.results.length)
			return refuse(index, "result count", "tool results", "count differs");
		for (const [at, result] of expected.results.entries()) {
			const wire = entry.results[at];
			if (result.id === undefined || wire.id !== result.id)
				return refuse(index, "result id", "tool results", `result=${at}`);
			if (
				result.real &&
				wire.status === "error" &&
				HOST_STAND_INS.has(wire.text)
			)
				return refuse(
					index,
					"content",
					"tool results",
					`result=${at} was replaced by the host's stand-in for a missing result`,
				);
			if (result.status !== undefined && wire.status !== result.status)
				return refuse(
					index,
					"content",
					"tool results",
					`status of result=${at}`,
				);
		}
		const last = index === planned.length - 1;
		const filled = index > 0 && fillsKiroEntry(entry.content, expected, last);
		const failure: PiKiroTextFailure | undefined = filled
			? undefined
			: (matchPiKiroText(entry.content, expected.tokens, {
					hostArea: index === 0,
					layoutFree,
					secrets,
					onHostArea,
				}) ??
				// Every token can be optional, but then the filler is missing.
				(index > 0 && !entry.content.trim()
					? { kind: "missing host row", at: 0, length: 0 }
					: undefined));
		if (failure)
			return refuse(index, "content", "user text", textDetail(failure));
		if (!last) continue;
		// The host may drop an image after the context hook, but leaves a note.
		const images = expected.results.reduce(
			(count, result) => count + result.images,
			expected.images,
		);
		const missing = images - entry.images;
		if (
			missing < 0 ||
			(missing > 0 &&
				![entry.content, ...entry.results.map((result) => result.text)].some(
					(text) => PI_OMP_IMAGE_NOTE.test(text),
				))
		)
			return refuse(
				index,
				"images",
				"images",
				`expected=${images} actual=${entry.images}`,
			);
	}
	return planned.length === actual.length
		? undefined
		: refuse(
				Math.min(planned.length, actual.length),
				"count",
				"entries",
				"count differs",
			);
}

/** Locate the start of the first conversation entry after Kiro's system prompt. */
export function piKiroFirstUserBorder(
	content: string,
	plan: PiKiroPlan | undefined,
	firstPrepared: string | undefined,
): number {
	let layoutFree = false;
	if (plan && !("unmodeled" in plan)) {
		const first = alternating(
			plan.entries,
			(uncertain) => uncertain === "sent",
		)[0];
		layoutFree = plan.layoutFree;
		if (first?.role === "user") {
			let border = -1;
			matchPiKiroText(content, first.tokens, {
				hostArea: true,
				layoutFree,
				secrets: new Map(),
				onHostArea: (prefix) => {
					border = prefix.length;
				},
			});
			// With no prepared anchor the exact comparison can accept the row,
			// but cannot separate its instructions from any added conversation.
			if (
				border >= 0 &&
				first.tokens.some(
					(token) => "own" in token || "literal" in token || "open" in token,
				)
			)
				return kiroRawBorder(content, border, layoutFree);
			// A difference in this entry can prevent a complete match. Its first
			// prepared piece is still evidence for where the system prompt ends.
			firstPrepared =
				first.tokens.find((token) => "own" in token)?.own ?? firstPrepared;
		}
	}
	if (!firstPrepared?.trim()) return 0;
	const position = content.indexOf(firstPrepared.trim());
	if (position >= 0) return position;
	const layout = layoutFree ? piKiroLayoutFree : (text: string) => text.trim();
	const anchor = layout(firstPrepared).slice(0, 24);
	if (!anchor) return 0;
	const border = layout(content).indexOf(anchor);
	return border < 0 ? 0 : kiroRawBorder(content, border, layoutFree);
}

/** Translate the comparator's layout-free position back to the original text. */
function kiroRawBorder(
	text: string,
	units: number,
	layoutFree: boolean,
): number {
	if (!layoutFree) return text.length - text.trimStart().length + units;
	let previous = "";
	for (let index = 0; index < text.length; index++) {
		const char = text[index];
		if (
			/\s/.test(char) ||
			((char === "-" || char === "|") && char === previous)
		)
			continue;
		if (units === 0) return index;
		units--;
		previous = char;
	}
	return text.length;
}

/**
 * Undefined when the request carries exactly the planned conversation.
 * `onHostArea` receives the text in front of the first message, which is the
 * host's system prompt.
 */
export function piKiroMismatch(
	payload: unknown,
	plan: PiKiroPlan,
	onHostArea?: (text: string) => void,
): string | undefined {
	const request = readPiKiroRequest(payload);
	if ("unreadable" in request)
		return `comparison=exception; Kiro request: ${request.unreadable}`;
	if ("unmodeled" in plan)
		return `comparison=exception; Kiro prepared history: unknown ${plan.unmodeled}`;
	const { entries, layoutFree } = plan;
	const compareKiroPlan = (keep: Parameters<typeof alternating>[1]) =>
		compareKiroEntries(
			alternating(entries, keep),
			request.entries,
			layoutFree,
			onHostArea,
		);
	const refusal = compareKiroPlan((uncertain) => uncertain === "sent");
	if (refusal && entries.some((entry) => entry.uncertain)) {
		// Judging by model name and host version can be wrong about every
		// uncertain message at once.
		if (!compareKiroPlan(() => true) || !compareKiroPlan(() => false))
			return undefined;
	}
	return refusal;
}
