import {
	piOmpSkillContent,
	piOmpSteeringCustom,
	piOmpUserHistory,
} from "./pi-dispatch-omp-user";
import { ompVersionBefore } from "./pi-harness-kind";

function object(value: unknown): Record<string, unknown> | undefined {
	return value && typeof value === "object" && !Array.isArray(value)
		? (value as Record<string, unknown>)
		: undefined;
}

const DEVELOPER_ORIGIN = Symbol("custom developer history");
export const PI_HISTORY_ORIGIN = Symbol("native history source");

// Native file rows opt in only after real serializer or real-host coverage.
// On other routes, leave fileMention unreadable so the guard keeps its earlier
// structural-check skip for that session, rather than guessing the provider rows.
const CHECKED_FILE_MENTION_APIS = new Set([
	"anthropic-messages",
	"openai-completions",
	"openai-responses",
	"azure-openai-responses",
	"openai-codex-responses",
	"google-generative-ai",
	"google-vertex",
	"google-gemini-cli",
	"bedrock-converse-stream",
	"ollama-chat",
	"kiro-api",
]);

/** Preserve custom messages' developer origin even when their wire role is user. */
export function piIsDeveloperHistory(
	message: Record<string, unknown>,
): boolean {
	return (
		message.role === "developer" ||
		Reflect.get(message, DEVELOPER_ORIGIN) === true
	);
}

/** The fields of the receiving model that decide whether it is sent quoted reasoning. */
interface ThinkingReader {
	api?: string;
	id?: string;
	provider?: string;
	identity?: unknown;
}

/**
 * Whether Oh My Pi leaves out its quote of interrupted thinking. From 19.2.0 a
 * model that refuses reasoning quoted back to it gets no row for the
 * "interrupted-thinking" message an earlier model's turn left in the session
 * (pi-coding-agent session/messages.ts, convertMessageAt: 19.2.0 :1289,
 * 19.8.10 :1552). The host asks its model catalogue (snapcompact.ts
 * readerIncludesThinking), whose rule is the same from 19.2.0 to 19.8.10: every
 * model of class "anthropic", and GitLab Duo's Claude models. The host stores
 * the class on the model it hands to extensions; without it the row is
 * expected, as on an older host. The rule is not applied on Kiro, whose
 * request check (piKiroPlan) needs the quote to accept either choice.
 */
function ompDropsThinkingQuote(
	message: Record<string, unknown>,
	ompHostVersion: string | undefined,
	model: ThinkingReader | undefined,
): boolean {
	return (
		message.role === "custom" &&
		message.customType === "interrupted-thinking" &&
		model !== undefined &&
		model.api !== "kiro-api" &&
		(object(model.identity)?.class === "anthropic" ||
			(model.provider === "gitlab-duo" &&
				/^duo-chat-(?:opus|sonnet|haiku)-/.test(model.id ?? ""))) &&
		!ompVersionBefore(ompHostVersion, [19, 2, 0])
	);
}

/**
 * Whether Oh My Pi sends no row for this message. From 19.0.0 its conversion
 * drops a custom message marked excludeFromContext (pi-coding-agent
 * session/messages.ts, convertToLlm case "custom": 19.4.3 :1267); 18.22.2 and
 * earlier send it like any other custom message. hookMessage has no such test.
 * A steering custom message is the exception: the host turns it into a user
 * message (wrapSteeringForModel, which sdk.ts runs before convertToLlm)
 * whatever its flag says, so it is always sent. A model that may not read
 * quoted reasoning gets no row for such a quote either; see
 * ompDropsThinkingQuote.
 */
export function piOmpExcludedCustom(
	message: Record<string, unknown>,
	ompHostVersion?: string,
	model?: ThinkingReader,
): boolean {
	return (
		(message.role === "custom" &&
			message.excludeFromContext === true &&
			!piOmpSteeringCustom(message, ompHostVersion) &&
			!ompVersionBefore(ompHostVersion, [19, 0, 0])) ||
		ompDropsThinkingQuote(message, ompHostVersion, model)
	);
}

/**
 * Whether Oh My Pi sends this message as a user turn that another agent wrote.
 * From 18.18.9 an "irc:incoming" custom message becomes one user row with
 * attribution "agent" that keeps all its content, text and images together,
 * whatever attribution the message has (pi-coding-agent session/messages.ts,
 * convertToLlm case "custom": 18.18.9 :1193, 19.8.10 :1311). 18.18.8 and
 * earlier send it like any other custom message, as a developer row. An
 * unreadable version is a current host, so the message is a user row there.
 */
export function piOmpIncomingAgentMessage(
	message: Record<string, unknown>,
	ompHostVersion?: string,
): boolean {
	return (
		message.role === "custom" &&
		message.customType === "irc:incoming" &&
		!ompVersionBefore(ompHostVersion, [18, 18, 9])
	);
}

/**
 * The media blocks Oh My Pi sends for one mentioned file; none for a text file.
 * From 19.6.0 a mentioned audio or video file goes into the row of the image
 * files, a video in place of its preview image (pi-coding-agent
 * session/messages.ts, convertToLlm case "fileMention", 19.8.10 :1276-1300).
 * 19.5.1 and earlier know only images there.
 */
export function piOmpMentionedMedia(
	file: Record<string, unknown> | undefined,
	ompHostVersion?: string,
): unknown[] {
	if (ompVersionBefore(ompHostVersion, [19, 6, 0]))
		return file?.image ? [file.image] : [];
	return [file?.video || file?.image, file?.audio].filter(Boolean);
}

/**
 * Map Oh My Pi custom messages and compaction summaries to their outgoing row
 * shapes. `model` is the receiving model, for the rows that depend on it.
 */
export function piAgentHistory(
	messages: readonly unknown[],
	api?: string,
	ompHostVersion?: string,
	model?: ThinkingReader,
): unknown[] {
	return messages.flatMap((value): unknown[] => {
		const message = object(value);
		if (!message) return [value];
		if (message.role === "user")
			return [piOmpUserHistory(message, ompHostVersion)];
		// Left out before the host's transform, so it neither takes a position
		// nor closes a tool-call window.
		if (piOmpExcludedCustom(message, ompHostVersion, model)) return [];
		if (message.role === "fileMention") {
			if (!api || !CHECKED_FILE_MENTION_APIS.has(api)) return [value];
			if (!Array.isArray(message.files)) return [value];
			const blocks = (file: unknown) =>
				piOmpMentionedMedia(object(file), ompHostVersion);
			const text = message.files.filter((file) => !blocks(file).length);
			const media = message.files.filter((file) => blocks(file).length);
			// OMP splits text files into a user-attributed developer row and media
			// files into a user row. Only their shapes are needed here; exact file
			// envelopes are indexed lazily by the foreign-row guard.
			return [
				...(text.length
					? [
							{
								...message,
								role: "user",
								attribution: "user",
								content: [{ type: "text", text: "File mention context" }],
								[DEVELOPER_ORIGIN]: true,
								[PI_HISTORY_ORIGIN]: { ...message, files: text },
							},
						]
					: []),
				...(media.length
					? [
							{
								...message,
								role: "user",
								attribution: "user",
								content: [
									{ type: "text", text: "Media file context" },
									...media.flatMap(blocks),
								],
								[PI_HISTORY_ORIGIN]: { ...message, files: media },
							},
						]
					: []),
			];
		}
		if (message.role === "compactionSummary") {
			// With blocks, OMP sends the summary literally; without blocks it renders a
			// nonempty context envelope even for an empty summary. Only row shape is
			// needed here, not the envelope's text. preparePiDispatch removes the cached
			// Responses payload from the outgoing summary so it cannot replace readable
			// history with provider-owned compaction items.
			return [
				{
					...message,
					role: "user",
					[PI_HISTORY_ORIGIN]: message,
					content:
						message.blocks !== undefined
							? [
									{ type: "text", text: message.summary },
									...(Array.isArray(message.blocks) ? message.blocks : []),
								]
							: [
									{ type: "text", text: "Compaction context envelope" },
									...(Array.isArray(message.images) ? message.images : []),
								],
				},
			];
		}
		if (message.role !== "custom" && message.role !== "hookMessage")
			return [value];
		// display is a UI flag, not a context filter. OMP drops only invalid content
		// here; empty content can still be omitted later by a provider serializer.
		if (typeof message.content !== "string" && !Array.isArray(message.content))
			return [];
		const content =
			typeof message.content === "string"
				? [{ type: "text", text: message.content }]
				: message.content;
		if (piOmpIncomingAgentMessage(message, ompHostVersion))
			return [{ ...message, role: "user", attribution: "agent", content }];
		const userInvoked =
			message.role === "custom" && message.attribution === "user";
		if (piOmpSteeringCustom(message, ompHostVersion)) {
			const text = content
				.filter((part) => object(part)?.type === "text")
				.map((part) => object(part)?.text)
				.join("\n");
			return [
				{
					...message,
					role: "user",
					[PI_HISTORY_ORIGIN]: message,
					content: [
						{
							type: "text",
							text: text.length ? "User interjection envelope" : "",
						},
						...content.filter((part) => object(part)?.type === "image"),
					],
				},
			];
		}
		if (userInvoked && message.customType === "skill-prompt")
			return [
				{
					...message,
					role: "user",
					[PI_HISTORY_ORIGIN]: message,
					content: piOmpSkillContent(message, content, ompHostVersion),
				},
			];
		const images = content.filter((part) => object(part)?.type === "image");
		// Most provider serializers encode developer arrays as user conversation
		// rows. Ollama instead sends developer content not attributed to the user
		// as system instructions.
		const developerRole =
			api === "ollama-chat" && message.attribution !== "user"
				? "developer"
				: "user";
		if (!images.length)
			return [
				{ ...message, role: developerRole, content, [DEVELOPER_ORIGIN]: true },
			];
		const texts = content.filter((part) => object(part)?.type === "text");
		return [
			...(texts.length
				? [
						{
							...message,
							role: developerRole,
							content: texts,
							[DEVELOPER_ORIGIN]: true,
						},
					]
				: []),
			{
				...message,
				role: "user",
				content: [
					{ type: "text", text: `Images attached to ${message.customType}.` },
					...images,
				],
			},
		];
	});
}
