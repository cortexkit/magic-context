import { piOmpRenderNotice } from "./pi-dispatch-omp-user";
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
 * host sends. The walk logic and both templates are the same in 19.3.0,
 * 19.4.0, 19.4.2 and 19.4.3; when a later host version changes either, this
 * file is the one place to update.
 */

/** live/prompts/voice-request.md, byte-identical in 19.3.0, 19.4.0, 19.4.2 and 19.4.3. */
export const PI_OMP_VOICE_REQUEST_TEMPLATE =
	"<system-notice>\nSpoken request, relayed by the omp Live voice model; your final answer to it is read aloud, condensed, and markdown structure is not spoken.\n- Work as usual with tools; only that final answer changes: short spoken prose, NEVER tables, code blocks, or long bullet lists. Names, numbers, or items asked for MUST appear in the sentences themselves.\n- Need a decision? Ask it in that answer, NEVER via interactive forms.\n- Your answer is spoken for you: NEVER produce audio files or claim you cannot speak.\n</system-notice>\n{{request}}\n";

/**
 * live/prompts/live-ended.md (byte-identical in 19.3.0, 19.4.0, 19.4.2 and
 * 19.4.3) as prompt.render returns it: the template has no values, and both of
 * the host's template engines drop its final newline and change nothing else.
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
 * A prompt the user wrote (isUserWrittenPrompt): a user message that is
 * neither agent-attributed nor synthetic, or a user-invoked skill prompt or a
 * collaboration guest's prompt. Magic Context's own history rows at the head
 * are user messages without either mark, so the host counts them too. A
 * collaboration prompt reaches the walk already turned into a user message
 * (wrapSteeringForModel runs first), so its excludeFromContext flag is not read.
 */
function userWrittenPrompt(message: Record<string, unknown>): boolean {
	if (message.role === "user")
		return message.attribution !== "agent" && message.synthetic !== true;
	if (message.role !== "custom" || message.attribution !== "user") return false;
	return (
		message.customType === "collab-prompt" ||
		(message.customType === "skill-prompt" && !message.excludeFromContext)
	);
}

/** liveVoiceScopeChange: truthy opens the scope, falsy closes it, undefined keeps it. */
function scopeChange(message: Record<string, unknown>): unknown {
	if (message.role === "compactionSummary") return message.liveVoiceOpen;
	if (includedCustom(message, LIVE_DELEGATION)) return true;
	if (includedCustom(message, LIVE_ENDED)) return false;
	if (!userWrittenPrompt(message)) return undefined;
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
		const change = scopeChange(message);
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
					PI_OMP_VOICE_REQUEST_TEMPLATE,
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
