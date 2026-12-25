/*
 * The assistant row Oh My Pi writes between a tool result and a user message.
 *
 * Mistral refuses a user message directly behind a tool result, so for a model
 * with compat.requiresAssistantAfterToolResult the host's Chat Completions
 * converter puts a fixed assistant row, the "bridge", between the two
 * (@oh-my-pi/pi-ai src/providers/openai-completions.ts convertMessages, 17.1.7
 * :1870-1881 and :2228-2233, 19.8.14 :2849-2860 and :3284-3289; the same
 * condition and text in every release between them that was compared). The host
 * decides it from the last message it wrote a row for:
 *
 * - Behind a run of tool results without media, each user or developer message
 *   gets a bridge in front of it until a message is sent. A blank message is
 *   left out after its bridge was written, so the next one gets another.
 * - Behind a run with images or audio, one bridge stands in front of the row
 *   that carries them. That row counts as a user message, so no other follows.
 */

/** The whole content of the bridge row. */
export const PI_CHAT_BRIDGE_TEXT = "I have processed the tool results.";

function object(value: unknown): Record<string, unknown> | undefined {
	return value && typeof value === "object" && !Array.isArray(value)
		? (value as Record<string, unknown>)
		: undefined;
}

/** Whether the host writes bridges for this model. */
export function piChatWritesBridges(
	model: { compat?: unknown } | undefined,
): boolean {
	return object(model?.compat)?.requiresAssistantAfterToolResult === true;
}

/** Whether a request row is exactly the row the host writes as a bridge. */
export function piIsChatBridge(value: unknown): boolean {
	const row = object(value);
	return (
		row?.role === "assistant" &&
		row.content === PI_CHAT_BRIDGE_TEXT &&
		Object.keys(row).length === 2
	);
}

/** The parts of a prepared row that say where bridges belong. */
interface BridgedRow {
	role: string;
	bridge?: true;
	/** On a row of tool media: the bridges the host writes when it drops all of them. */
	bridgesWithoutMedia?: number;
}

/**
 * How many bridges the prepared rows have at `at`, directly behind a run of
 * tool results, and how many can stand there when an unprepared message follows.
 */
function preparedBridges(expected: readonly BridgedRow[], at: number) {
	let next = at;
	while (expected[next]?.bridge) next++;
	let count = next - at;
	// The caller found no media row there: the host dropped the media.
	const withoutMedia = expected[next]?.bridgesWithoutMedia;
	if (withoutMedia !== undefined) {
		count = withoutMedia;
		next++;
	}
	// The last bridge belongs to the user message behind it. Without one, all of
	// them belong to blank messages, and the unprepared message adds its own.
	return { count, most: expected[next]?.role === "user" ? count : count + 1 };
}

/**
 * `filtered` is `payload` without some user messages that were not prepared: a
 * date reminder of the host, or a message another extension added. When such a
 * message stood behind a tool result, the host wrote a bridge for it, or wrote
 * for it the bridge that the next prepared message would have had. This returns
 * `filtered` with the bridges the host writes without the removed messages.
 * Only a bridge between a tool result and a removed message is touched, and
 * only when the prepared rows allow the number found there.
 */
export function piWithSettledBridges(
	payload: unknown,
	filtered: unknown,
	expected: readonly BridgedRow[] | undefined,
): unknown {
	const rows = object(payload)?.messages;
	const envelope = object(filtered);
	const messages = envelope?.messages;
	if (!expected || !Array.isArray(rows) || !Array.isArray(messages))
		return filtered;
	const kept = new Set<unknown>(messages);
	const behindResult = expected.flatMap((row, index) =>
		row.role === "toolResult" ? [index + 1] : [],
	);
	const settled: unknown[] = [];
	let results = 0;
	let bridges = 0;
	let open = false;
	for (const row of rows) {
		if (!kept.has(row)) {
			const at = behindResult[results - 1];
			if (open && bridges && at !== undefined) {
				const { count, most } = preparedBridges(expected, at);
				if (bridges <= most) {
					const bridge = settled[settled.length - 1];
					settled.length -= bridges;
					for (let index = 0; index < count; index++) settled.push(bridge);
				}
			}
			open = false;
			continue;
		}
		settled.push(row);
		if (object(row)?.role === "tool") {
			results++;
			bridges = 0;
			open = true;
		} else if (open && piIsChatBridge(row)) bridges++;
		else open = false;
	}
	return { ...envelope, messages: settled };
}
