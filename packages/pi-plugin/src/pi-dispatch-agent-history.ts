import { piOmpUserHistory } from "./pi-dispatch-omp-user";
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

/**
 * Whether Oh My Pi sends no row for this message. From 19.0.0 its conversion
 * drops a custom message marked excludeFromContext (pi-coding-agent
 * session/messages.ts, convertToLlm case "custom": 19.4.3 :1267); 18.22.2 and
 * earlier send it like any other custom message. hookMessage has no such test.
 * A collaboration guest's prompt is the exception: the host turns it into a
 * steering user message (wrapSteeringForModel, which sdk.ts runs before
 * convertToLlm) whatever its flag says, so it is always sent.
 */
export function piOmpExcludedCustom(
	message: Record<string, unknown>,
	ompHostVersion?: string,
): boolean {
	return (
		message.role === "custom" &&
		message.excludeFromContext === true &&
		!(
			message.customType === "collab-prompt" && message.attribution === "user"
		) &&
		!ompVersionBefore(ompHostVersion, [19, 0, 0])
	);
}

/** Map Oh My Pi custom messages and compaction summaries to their outgoing row shapes. */
export function piAgentHistory(
	messages: readonly unknown[],
	api?: string,
	ompHostVersion?: string,
): unknown[] {
	return messages.flatMap((value): unknown[] => {
		const message = object(value);
		if (!message) return [value];
		if (message.role === "user")
			return [piOmpUserHistory(message, ompHostVersion)];
		// Left out before the host's transform, so it neither takes a position
		// nor closes a tool-call window.
		if (piOmpExcludedCustom(message, ompHostVersion)) return [];
		if (message.role === "fileMention") {
			if (!api || !CHECKED_FILE_MENTION_APIS.has(api)) return [value];
			if (!Array.isArray(message.files)) return [value];
			const text = message.files.filter((file) => !object(file)?.image);
			const images = message.files.flatMap((file) =>
				object(file)?.image ? [object(file)!.image] : [],
			);
			// OMP 18.18.6 splits text files into a user-attributed developer row
			// and image files into a user row. Only their shapes are needed here;
			// exact file envelopes are indexed lazily by the foreign-row guard.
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
				...(images.length
					? [
							{
								...message,
								role: "user",
								attribution: "user",
								content: [
									{ type: "text", text: "Image file context" },
									...images,
								],
								[PI_HISTORY_ORIGIN]: {
									...message,
									files: message.files.filter((file) => object(file)?.image),
								},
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
		const userInvoked =
			message.role === "custom" && message.attribution === "user";
		if (userInvoked && message.customType === "collab-prompt") {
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
			return [{ ...message, role: "user", content }];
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
