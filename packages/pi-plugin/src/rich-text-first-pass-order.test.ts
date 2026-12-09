import { afterEach, expect, spyOn, test } from "bun:test";
import * as settledStore from "@magic-context/core/features/magic-context/pi-rich-text-settled-at";
import * as decisionLog from "@magic-context/core/features/magic-context/transform-decision-log";
import {
	fixture,
	type Message,
	opus,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import { forgetPiRichTextSettleStateForTests } from "./rich-text-settle-time-pi";
import { assistantMessage, heavyReasoningUsage } from "./test-utils.test";

// After a restart the first pass compares the request it is about to send
// with the saved request, message by message (rich-text-first-pass-pi.ts).
// Oh My Pi can read a message back from its session file with the same fields
// in another order: on 19.4.4 its model-agents notice comes back with
// `display` moved in front of `details`. A message's top-level fields are
// compared as a set, so the signed reasoning behind the notice is kept; the
// key order inside a field (a tool call's arguments) still counts, because it
// can reach the request.

afterEach(runCleanups);

const start = 1_800_000_000_000;
const rich = (offset: number, text: string): Message => ({
	role: "user",
	timestamp: start + offset,
	content: [{ type: "text", text }],
	richText: [text],
});
const reasoned = (
	offset: number,
	signature: string,
	call?: Record<string, unknown>,
): Message =>
	assistantMessage("answer", start + offset, {
		api: opus.api,
		provider: opus.provider,
		model: opus.id,
		usage: heavyReasoningUsage(),
		...(call ? { stopReason: "toolUse" } : {}),
		content: [
			{ type: "thinking", thinking: "reason", thinkingSignature: signature },
			{ type: "text", text: "answer" },
			...(call
				? [{ type: "toolCall", id: "call-1", name: "read", arguments: call }]
				: []),
		],
	}) as Message;
const toolResult = (offset: number): Message => ({
	role: "toolResult",
	timestamp: start + offset,
	toolCallId: "call-1",
	toolName: "read",
	isError: false,
	content: [{ type: "text", text: "file contents" }],
});

// The notice as Oh My Pi 19.4.4 held it in memory and as it read it back from
// the session file after a restart (a real run): the same seven fields and
// values, `display` in another place.
const NOTICE_CONTENT =
	'<system-notice id="session-agents">\nUser-tagged model agents changed. These `m<N>` pseudonyms are the `agent` names accepted by `task` and eval `agent()`/`workpool()`, each pinned to the model the user tagged; spawn one only when the user names it. This lists only what changed; any pseudonym not named here is unaffected.\nNow available:\n- `m1`: Mock Opus 5.5 (mock/claude-opus-5-5) \u2014 general-purpose agent pinned to this model, tagged by the user.\n</system-notice>';
const noticeInMemory = (offset: number): Message => ({
	role: "custom",
	customType: "session-agent-notice",
	content: NOTICE_CONTENT,
	details: { added: ["m1"], removed: [] },
	attribution: "agent",
	display: false,
	timestamp: start + offset,
});
const noticeReloaded = (offset: number): Message => ({
	role: "custom",
	customType: "session-agent-notice",
	content: NOTICE_CONTENT,
	display: false,
	details: { added: ["m1"], removed: [] },
	attribution: "agent",
	timestamp: start + offset,
});

const signatures = (messages: readonly Message[]) =>
	messages.flatMap((message) =>
		message.role === "assistant" && Array.isArray(message.content)
			? (message.content as Message[]).flatMap((part) =>
					part.type === "thinking" ? [part.thinkingSignature] : [],
				)
			: [],
	);

/**
 * Serves `before` (its last message answered by a reply with thinking), then
 * restarts the process and runs the first pass on `after`; returns that
 * pass's request and the cache-rewrite decisions it recorded.
 */
async function acrossRestart(
	session: string,
	before: Message[],
	after: (answered: Message[]) => Message[],
) {
	const f = fixture(session, before, opus, {}, true);
	// A settle time in the past, so the first pass keeps the signed blocks.
	expect(settledStore.recordPiRichTextRowsSettledAt(f.db, session, 1)).toBe(
		true,
	);
	// The first pass of a session strips old signed thinking; the answers are
	// made after it.
	await f.pass(0, before.slice(0, 1));
	const served = await f.pass(0, before);
	const answered = [...before, reasoned(50, "sig-next"), rich(51, "THIRD")];
	f.restart();
	forgetPiRichTextSettleStateForTests(f.db);
	const record = spyOn(decisionLog, "recordPendingPiTransformDecision");
	try {
		const out = await f.pass(0, after(answered));
		const rewrites = record.mock.calls.filter(
			([id, decision]) => id === session && decision.bustedThisPass,
		).length;
		return { served, out, rewrites, logs: f.logs };
	} finally {
		record.mockRestore();
	}
}

test("after a restart, the model-agents notice read back with its fields in another order keeps the reasoning behind it", async () => {
	const before = [
		rich(1, "FIRST QUESTION"),
		noticeInMemory(2),
		reasoned(3, "sig-a"),
		rich(4, "SECOND QUESTION"),
	];
	const { served, out, rewrites } = await acrossRestart(
		"rich-first-pass-notice-order",
		before,
		(answered) =>
			answered.map((message) =>
				message.role === "custom" ? noticeReloaded(2) : message,
			),
	);
	expect(signatures(served)).toEqual(["sig-a"]);
	expect(signatures(out)).toEqual(["sig-a", "sig-next"]);
	expect(rewrites).toBe(0);
});

test("after a restart, a tool call whose arguments come back with their keys in another order removes the reasoning from it on", async () => {
	const before = [
		rich(1, "FIRST QUESTION"),
		reasoned(2, "sig-a", { path: "a.ts", offset: 1 }),
		toolResult(3),
		reasoned(4, "sig-b"),
		rich(5, "SECOND QUESTION"),
	];
	const { served, out, rewrites } = await acrossRestart(
		"rich-first-pass-argument-order",
		before,
		(answered) =>
			answered.map((message) =>
				message.timestamp === start + 2
					? reasoned(2, "sig-a", { offset: 1, path: "a.ts" })
					: message,
			),
	);
	expect(signatures(served)).toEqual(["sig-a", "sig-b"]);
	expect(signatures(out)).toEqual([]);
	expect(rewrites).toBe(1);
});
