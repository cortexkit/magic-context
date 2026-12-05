import { piIsDeveloperHistory } from "./pi-dispatch-agent-history";

/**
 * Session rows that a request sends as leading `developer` items.
 *
 * The request reader treats every `system`/`developer` item in front of the
 * first conversation row as instructions and does not count it. On a lane
 * where Oh My Pi keeps the `developer` role for session rows that came from
 * developer-source history (autoloaded skill prompts, other custom messages,
 * text file mentions), a request without a user row in front of them, such as
 * a subagent's first request, starts with those rows. The prepared side then
 * says how many of them to expect, and the reader counts exactly that many
 * of the last leading items as conversation rows.
 */

function object(value: unknown): Record<string, unknown> | undefined {
	return value && typeof value === "object" && !Array.isArray(value)
		? (value as Record<string, unknown>)
		: undefined;
}

/**
 * Whether Oh My Pi sends developer-source session rows as `developer` items on
 * this lane. The Codex Responses converter passes each row's role through
 * (@oh-my-pi/pi-ai 18.2.6 providers/openai-codex-responses.ts:4581-4609).
 * Plain and Azure Responses push the same array-content rows as `user`
 * (openai-responses.ts / openai-shared.ts buildResponsesInput), and Chat
 * Completions sets `user` in its array-content branch (openai-completions.ts
 * convertMessages). Those lanes can still put the system prompt in a leading
 * `developer` item, which must stay uncounted, so the model's developer-role
 * capability is deliberately not consulted here. A new lane that keeps the
 * role is added here.
 */
export function piKeepsDeveloperSessionRows(api: string | undefined): boolean {
	return api === "openai-codex-responses";
}

/**
 * Whether every supported host version sends this prepared row as a leading
 * `developer` item. From 18.18.9 Oh My Pi sends an "irc:incoming" custom
 * message as `user` while older versions send it as a generic custom row
 * (pi-coding-agent session/messages.ts, convertToLlm case "custom"; 19.4.3
 * :1274-1297). The role depends on the host version, which is not read here,
 * so the leading count stops at such a row.
 *
 * A custom message marked excludeFromContext is no exception: from 19.0.0 the
 * host sends no row for it (19.4.3 :1267), and piAgentHistory has already
 * left it out of the prepared rows for such a host, so a row that reaches this
 * check comes from an older host, which sends it like any other custom row.
 */
function certainDeveloperRow(source: unknown): boolean {
	const row = object(source);
	return (
		!!row && piIsDeveloperHistory(row) && row.customType !== "irc:incoming"
	);
}

/**
 * How many prepared rows, from the first, the host sends as leading
 * `developer` items. `sources` holds the source message of each prepared row
 * in row order. Zero when no such row exists or the lane sends them as `user`.
 *
 * Also zero when no row without the developer-source flag follows them. When
 * a Codex request has no item other than `developer` ones, the host appends a
 * `user` item that copies the last instruction
 * (openai-codex/request-transformer.ts:434-487 in 18.2.6). That copy is not
 * modeled here, so such a request keeps the reader's earlier behaviour.
 */
export function piLeadingSessionRows(
	api: string | undefined,
	sources: readonly unknown[],
): number {
	if (!piKeepsDeveloperSessionRows(api)) return 0;
	let count = 0;
	while (count < sources.length && certainDeveloperRow(sources[count])) count++;
	if (!count) return 0;
	return sources
		.slice(count)
		.some((source) => !piIsDeveloperHistory(object(source) ?? {}))
		? count
		: 0;
}

/** Closed vocabulary, so a shared issue report keeps the value. */
export type PiLeadingAlignmentKind = "yes" | "no" | "none";

/** What the reader did with the leading instruction items of one request. */
export interface PiLeadingRowsReport {
	/** Leading items not counted as rows. */
	instructions: number;
	/** yes: the expected rows were counted; no: they did not line up; none: none expected. */
	aligned: PiLeadingAlignmentKind;
}

/**
 * The index of the first leading item to count as a conversation row, or
 * undefined when every leading item stays an instruction.
 *
 * The leading run is the items the reader skips before its first row: every
 * `system` or `developer` item, with Responses reasoning items (which never
 * form a row) passed over. When `expected` rows are due and the last
 * `expected` items of that run are all `developer` items, they are the session
 * rows, in order. Otherwise nothing is counted and the reader behaves as it
 * did before these rows were modeled.
 *
 * The counted rows are compared like a developer item further into a request:
 * by role, calls and results, not by text. That is enough for what the check
 * protects against, content Magic Context removed coming back or content it
 * kept being changed: these rows are custom messages and file mentions, which
 * the transform passes through untouched (they have no taggable parts), and a
 * session that can expect them has no history head, so no history cut removes
 * them either. What remains is that a leading session row the host or another
 * extension added or lost cannot be told from an instruction item when
 * instruction items stand in front. That is weaker than for the same rows
 * after a user row, where each is positioned and counted, and stronger than
 * ignoring every leading developer item.
 */
export function piLeadingSessionStart(
	messages: readonly unknown[],
	responses: boolean,
	expected: number,
	report?: PiLeadingRowsReport,
): number | undefined {
	const run: number[] = [];
	for (let index = 0; index < messages.length; index++) {
		const message = object(messages[index]);
		if (!message) break;
		if (message.role === "system" || message.role === "developer")
			run.push(index);
		else if (!(responses && message.type === "reasoning")) break;
	}
	const counted =
		expected > 0 &&
		run.length >= expected &&
		run
			.slice(run.length - expected)
			.every((index) => object(messages[index])?.role === "developer");
	if (report) {
		report.instructions = counted ? run.length - expected : run.length;
		report.aligned = expected > 0 ? (counted ? "yes" : "no") : "none";
	}
	return counted ? run[run.length - expected] : undefined;
}

/** Closed vocabulary, so a shared issue report keeps the value. */
export type PiWireRoleKind =
	| "user"
	| "assistant"
	| "developer"
	| "system"
	| "tool"
	| "model"
	| "none"
	| "missing"
	| "other";

const WIRE_ROLES: ReadonlySet<string> = new Set([
	"user",
	"assistant",
	"developer",
	"system",
	"tool",
	"model",
]);

/** The role a wire row really had: none for items without one (Responses calls and results). */
export function piWireRoleKind(
	row: { wireRole?: unknown } | undefined,
): PiWireRoleKind {
	if (!row) return "missing";
	if (row.wireRole === undefined) return "none";
	return typeof row.wireRole === "string" && WIRE_ROLES.has(row.wireRole)
		? (row.wireRole as PiWireRoleKind)
		: "other";
}

/**
 * Whether a wire row's own role differs from the role the comparison read it
 * as. Gemini's "model" is the assistant, and a row without a role of its own
 * has nothing to differ.
 */
export function piWireRoleDiffers(
	row: { role: string; wireRole?: unknown } | undefined,
): boolean {
	if (!row || row.wireRole === undefined) return false;
	const normalized = row.wireRole === "model" ? "assistant" : row.wireRole;
	return normalized !== row.role;
}
