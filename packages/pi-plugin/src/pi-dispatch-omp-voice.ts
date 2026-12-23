import { piOmpRenderNotice, piOmpSteeringCustom } from "./pi-dispatch-omp-user";
import { ompVersionBefore } from "./pi-harness-kind";

/**
 * The rows Oh My Pi Live voice mode adds when the host converts a history.
 * When the live voice model hands a spoken request to the agent, the host
 * records a "live-delegation" custom message. From 19.3.0 the host's
 * conversion (pi-coding-agent session/messages.ts) does two things with it:
 *
 * - it wraps the request text in the voice-request notice (convertToLlm case
 *   "custom", 19.4.3 :1299-1306, 19.3.0 :1236-1244);
 * - it walks the history with one "voice scope" flag and, when a prompt the
 *   user wrote outside the call follows an open scope, puts a "Live voice
 *   session ended" notice row right in front of that prompt
 *   (liveVoiceScopeChange, liveEndedNotice and convertMessageAt, 19.4.3
 *   :1366-1451, 19.3.0 :1295-1372). No host code saves that notice, so it is
 *   rebuilt on every request and every later request of the session holds it.
 *
 * This module applies both to the prepared messages, before their rows are
 * modelled, so the full-request projection and the chain tail expect what the
 * host sends. The walk logic is the same from 19.3.0 to 19.8.10, except that
 * 19.8.2 made a request from /btw a prompt the user wrote. The ended notice has
 * not changed either; the voice-request notice was rewritten in 19.7.0. When a
 * later host version changes any of them, this file is the one place to update.
 */

/** live/prompts/voice-request.md, byte-identical from 19.3.0 to 19.6.1. */
export const PI_OMP_VOICE_REQUEST_TEMPLATE =
	"<system-notice>\nSpoken request, relayed by the omp Live voice model; your final answer to it is read aloud, condensed, and markdown structure is not spoken.\n- Work as usual with tools; only that final answer changes: short spoken prose, NEVER tables, code blocks, or long bullet lists. Names, numbers, or items asked for MUST appear in the sentences themselves.\n- Need a decision? Ask it in that answer, NEVER via interactive forms.\n- Your answer is spoken for you: NEVER produce audio files or claim you cannot speak.\n</system-notice>\n{{request}}\n";

/** The fixed lines of live/prompts/voice-request.md, byte-identical from 19.7.0 to 19.8.12. */
const VOICE_REQUEST_LINES = [
	"<system-notice>",
	"Spoken request, relayed by the omp Live voice model; your final answer to it is read aloud, condensed, and markdown structure is not spoken.",
	"- Work as usual with tools; only that final answer changes: short spoken prose, NEVER tables, code blocks, or long bullet lists. Names, numbers, or items asked for MUST appear in the sentences themselves.",
	"- Need decisions? Ask exactly one question per answer, the most important first; the rest wait for later turns. Ask in that answer, NEVER via interactive forms.",
	"- Your answer is spoken for you: NEVER produce audio files or claim you cannot speak.",
	"- Speech transcripts may contain mistakes, unfinished phrases, and later corrections: go by the latest context; unclear detail that matters → ask, NEVER guess.",
	"- Work likely to take more than ~30 seconds → start it in the background (task subagents or async jobs), reply right away with one sentence on what is running, and end your turn so the conversation goes on. When it reports back, your answer about it is spoken automatically.",
];
const VOICE_BUSY_LINE =
	"- You were in the middle of other work when this arrived. Reply to it in the text of your very next message, one or two spoken sentences: the answer if you know it, otherwise what you'll do. Then continue the other work. That text is spoken to the user right away.";
const VOICE_CONVERSATION_LINE =
	'Spoken since the previous request (oldest first; "You (spoken)" is what the voice said for you):';

/**
 * live/prompts/live-ended.md (byte-identical from 19.3.0 to 19.8.12) as
 * prompt.render returns it: the template has no values, and both of the host's
 * template engines drop its final newline and change nothing else.
 */
export const PI_OMP_LIVE_ENDED_TEXT =
	"<system-notice>\nLive voice session ended. User reads the screen again: normal formatting resumes. A final message sent after the session closed was not read aloud.\n</system-notice>";

const LIVE_DELEGATION = "live-delegation";
const LIVE_ENDED = "live-ended";

function object(value: unknown): Record<string, unknown> | undefined {
	return value && typeof value === "object" && !Array.isArray(value)
		? (value as Record<string, unknown>)
		: undefined;
}

function includedCustom(
	message: Record<string, unknown>,
	customType: string,
): boolean {
	return (
		message.role === "custom" &&
		message.customType === customType &&
		!message.excludeFromContext
	);
}

/**
 * The voice-request notice from 19.7.0 on, with the placeholder of the request
 * on its last line (session/messages.ts, convertToLlm case "custom", 19.7.0
 * :1333-1343, 19.8.10 :1337-1347). The message's details say whether the agent
 * was busy and hold what was spoken since the previous request
 * (liveDelegationConversation skips a turn it cannot read).
 *
 * The template engine lays a spoken text out like this (pi-utils 19.8.10
 * src/template.ts, Writer.value): its lines are kept as they are, an empty text
 * leaves no space behind the colon, and a line break at its end becomes one
 * blank line in front of the next turn.
 */
function voiceRequestTemplate(details: Record<string, unknown> | undefined) {
	const lines = [...VOICE_REQUEST_LINES];
	if (details?.whileBusy === true) lines.push(VOICE_BUSY_LINE);
	const turns = (
		Array.isArray(details?.conversation) ? details.conversation : []
	).flatMap((value) => {
		const turn = object(value);
		return typeof turn?.text === "string" &&
			(turn.role === "user" || turn.role === "assistant")
			? [{ spoken: turn.role === "assistant", text: turn.text }]
			: [];
	});
	if (turns.length) lines.push("", VOICE_CONVERSATION_LINE);
	let blank = false;
	for (const { spoken, text } of turns) {
		if (blank) lines.push("");
		const speaker = spoken ? "- You (spoken):" : "- User:";
		const spokenLines = (text ? `${speaker} ${text}` : speaker).split("\n");
		blank = spokenLines.length > 1 && spokenLines.at(-1) === "";
		lines.push(...(blank ? spokenLines.slice(0, -1) : spokenLines));
	}
	return `${lines.join("\n")}\n</system-notice>\n{{request}}\n`;
}

/**
 * A prompt the user wrote (isUserWrittenPrompt): a user message that is
 * neither agent-attributed nor synthetic, a user-invoked skill prompt or a
 * steering custom message (piOmpSteeringCustom). Magic Context's own history
 * rows at the head are user messages without either mark, so the host counts
 * them too. A steering custom message reaches the walk already turned into a
 * user message (wrapSteeringForModel runs first), so its excludeFromContext
 * flag is not read.
 */
function userWrittenPrompt(
	message: Record<string, unknown>,
	ompHostVersion: string | undefined,
): boolean {
	if (message.role === "user")
		return message.attribution !== "agent" && message.synthetic !== true;
	return (
		piOmpSteeringCustom(message, ompHostVersion) ||
		(message.role === "custom" &&
			message.attribution === "user" &&
			message.customType === "skill-prompt" &&
			!message.excludeFromContext)
	);
}

/** liveVoiceScopeChange: truthy opens the scope, falsy closes it, undefined keeps it. */
function scopeChange(
	message: Record<string, unknown>,
	ompHostVersion: string | undefined,
): unknown {
	if (message.role === "compactionSummary") return message.liveVoiceOpen;
	if (includedCustom(message, LIVE_DELEGATION)) return true;
	if (includedCustom(message, LIVE_ENDED)) return false;
	if (!userWrittenPrompt(message, ompHostVersion)) return undefined;
	const inCall =
		message.role === "user"
			? message.duringLiveCall
			: object(message.details)?.duringLiveCall === true;
	return inCall ? undefined : false;
}

/**
 * The prepared messages with the voice rows the host adds, for modelling
 * provider rows only; never served. Returns `messages` itself when the host
 * predates voice rows or nothing in the history can open or close a voice
 * scope, which is one scan without copies.
 */
export function piOmpVoiceRows(
	messages: readonly unknown[],
	ompHostVersion?: string,
): readonly unknown[] {
	if (ompVersionBefore(ompHostVersion, [19, 3, 0])) return messages;
	const relevant = messages.some((value) => {
		const message = object(value);
		return (
			!!message &&
			(includedCustom(message, LIVE_DELEGATION) ||
				includedCustom(message, LIVE_ENDED) ||
				(message.role === "compactionSummary" && !!message.liveVoiceOpen))
		);
	});
	if (!relevant) return messages;
	const out: unknown[] = [];
	let open: unknown = false;
	for (const value of messages) {
		const message = object(value);
		// Assistant turns never change the scope (convertMessageAt returns first).
		if (!message || message.role === "assistant") {
			out.push(value);
			continue;
		}
		const change = scopeChange(message, ompHostVersion);
		if (change !== undefined) {
			const wasOpen = open;
			open = change;
			if (includedCustom(message, LIVE_ENDED)) {
				// A saved notice with no open scope would repeat one already sent.
				if (!wasOpen) continue;
			} else if (wasOpen && !change) {
				out.push({
					role: "custom",
					customType: LIVE_ENDED,
					content: PI_OMP_LIVE_ENDED_TEXT,
					display: false,
					attribution: "agent",
					timestamp: message.timestamp,
				});
			}
		}
		if (
			includedCustom(message, LIVE_DELEGATION) &&
			typeof message.content === "string"
		) {
			out.push({
				...message,
				content: piOmpRenderNotice(
					ompVersionBefore(ompHostVersion, [19, 7, 0])
						? PI_OMP_VOICE_REQUEST_TEMPLATE
						: voiceRequestTemplate(object(message.details)),
					"{{request}}",
					message.content,
					ompHostVersion,
				),
			});
			continue;
		}
		out.push(value);
	}
	return out;
}
