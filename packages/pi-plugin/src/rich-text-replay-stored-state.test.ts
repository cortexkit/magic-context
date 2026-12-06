import { afterEach, expect, spyOn, test } from "bun:test";
import { join } from "node:path";
import * as settledStore from "@magic-context/core/features/magic-context/pi-rich-text-settled-at";
import * as storage from "@magic-context/core/features/magic-context/storage";
import {
	getTagsBySession,
	queuePendingOp,
	updateTagStatus,
} from "@magic-context/core/features/magic-context/storage";
import * as decisionLog from "@magic-context/core/features/magic-context/transform-decision-log";
import {
	captureSlot,
	getSlot,
} from "@magic-context/core/hooks/magic-context/lkg-slot";
import { Database } from "@magic-context/core/shared/sqlite";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";
import { createTestTempDir } from "@magic-context/core/shared/test-temp-dir";
import {
	fixture,
	type Message,
	opus,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import { contentText, hostText } from "./__tests__/rich-text-host-view";
import { projectPiReplayDrops } from "./pass-tag-projection-pi";
import { queuePiIdentityRebuild } from "./pi-tag-identity-repair";
import { observePiWriterAdmission } from "./pi-writer-admission-test-support";
import {
	applyPiStoredStateToReplay,
	PiReplayUnattributedDropError,
} from "./replay-stored-state-pi";
import { finishPiRichTextReplay } from "./rich-text-release-pi";
import { forgetPiRichTextSettleStateForTests } from "./rich-text-settle-time-pi";
import * as tagSnapshot from "./tag-snapshot-pi";
import { assistantMessage, heavyReasoningUsage } from "./test-utils.test";

/*
 * Resent requests are brought up to the store's drops before they are sent
 * (applyPiStoredStateToReplay): the writer-admission replay when the store
 * cannot be read, or when its drops would change text in front of kept
 * reasoning, and the held tag-identity replay, which matches stored drops by
 * message address only.
 */

afterEach(runCleanups);

const start = 1_800_000_000_000;
const rich = (offset: number, text: string): Message => ({
	role: "user",
	timestamp: start + offset,
	content: [{ type: "text", text }],
	richText: [text],
});
const rowAt = (messages: Message[], offset: number): Message => {
	const row = messages.find((message) => message.timestamp === start + offset);
	if (!row) throw new Error(`missing row ${offset}`);
	return row;
};
const tagOf = (
	f: ReturnType<typeof fixture>,
	session: string,
	offset: number,
) => {
	const tag = getTagsBySession(f.db, session).find(
		(row) =>
			row.type === "message" &&
			row.messageId.startsWith(`entry-${start + offset}:`),
	);
	if (!tag) throw new Error(`missing tag of row ${offset}`);
	return tag;
};

/**
 * Holds the store's writer lock on a second connection while `run` starts a
 * pass, until the handler's first retry had its chance to resend the saved
 * request; then the pass gets the writer.
 */
async function underWriterLock<T>(
	f: ReturnType<typeof fixture>,
	path: string,
	run: () => Promise<T>,
): Promise<T> {
	let locker: Database | undefined = new Database(path);
	const release = () => {
		if (!locker) return;
		locker.exec("ROLLBACK");
		closeQuietly(locker);
		locker = undefined;
	};
	const admission = observePiWriterAdmission(undefined, release);
	f.db.exec("PRAGMA busy_timeout=0");
	locker.exec("BEGIN IMMEDIATE");
	// The fixture writes session meta before each pass; under the held lock
	// only the handler's own writer admission may wait.
	const meta = spyOn(storage, "updateSessionMeta").mockImplementation(
		() => undefined as never,
	);
	try {
		return await run();
	} finally {
		meta.mockRestore();
		release();
		admission.restore();
	}
}

test("stated limit (a resent request while the store cannot be read): the writer-admission replay goes out as this process saved it", async () => {
	const { dir, cleanup } = createTestTempDir("rich-replay-unreadable-");
	const path = join(dir, "context.db");
	const session = "rich-replay-unreadable";
	const input = [rich(1, "OLD TEXT DROPPED ELSEWHERE"), rich(3, "LATEST")];
	const f = fixture(session, input, opus, {}, true, path);
	const write = spyOn(
		settledStore,
		"recordPiRichTextRowsSettledAt",
	).mockImplementation(() => false);
	try {
		await f.pass(0, input);
		const oldSlot = getSlot(session);
		if (!oldSlot) throw new Error("missing old slot");
		queuePendingOp(f.db, session, tagOf(f, session, 1).tagNumber, "drop");
		await f.flush();
		await f.pass(90, input);
		// This process still holds its older saved request.
		expect(captureSlot(session, oldSlot)).toBe(true);
		const read = tagSnapshot.getPiPassTagSnapshotView;
		const unreadable = spyOn(
			tagSnapshot,
			"getPiPassTagSnapshotView",
		).mockImplementation((db, id) => {
			if ((new Error().stack ?? "").includes("applyPiStoredStateToReplay"))
				throw new Error("disk I/O error");
			return read(db, id);
		});
		let out: Message[];
		let decisions: number;
		try {
			// A resend that removes no reasoning records no rewrite.
			({ out, decisions } = await resendDecisions(session, () =>
				underWriterLock(f, path, () =>
					f.pass(0, [
						...input,
						{
							role: "user",
							timestamp: start + 9,
							content: [{ type: "text", text: "NEW TAIL" }],
						},
					]),
				),
			));
		} finally {
			unreadable.mockRestore();
		}
		expect(decisions).toBe(0);
		const logs = f.logs.join("\n");
		expect(logs).toContain(
			"the store could not be read for a resent request: disk I/O error; resending the saved request as this process saved it",
		);
		expect(logs).toContain("LKG replay served");
		expect(hostText(rowAt(out, 1))).toContain("OLD TEXT DROPPED ELSEWHERE");
	} finally {
		write.mockRestore();
		cleanup();
	}
});

test("a writer-admission replay whose stored drops would change text in front of kept reasoning is not resent", async () => {
	const { dir, cleanup } = createTestTempDir("rich-replay-prefix-");
	const path = join(dir, "context.db");
	const session = "rich-replay-prefix";
	const input: Message[] = [
		rich(1, "FIRST QUESTION"),
		assistantMessage("answer", start + 2, {
			api: opus.api,
			provider: opus.provider,
			model: opus.id,
			usage: heavyReasoningUsage(),
			content: [
				{ type: "thinking", thinking: "reason", thinkingSignature: "sig" },
				{ type: "text", text: "answer" },
			],
		}) as Message,
		rich(3, "SECOND QUESTION"),
	];
	const f = fixture(session, input, opus, {}, true, path);
	// A settle time in the past, so the first pass keeps the signed block.
	expect(settledStore.recordPiRichTextRowsSettledAt(f.db, session, 1)).toBe(
		true,
	);
	// The first pass of a session strips old signed thinking; the answer is
	// made after it.
	await f.pass(0, input.slice(0, 1));
	await f.pass(0, input);
	expect(JSON.stringify(getSlot(session)?.jsonPrefix)).toContain("thinking");
	// Another process dropped the first question; this process's saved
	// request still holds its text, in front of the kept reasoning.
	updateTagStatus(f.db, session, tagOf(f, session, 1).tagNumber, "dropped");
	const out = await underWriterLock(f, path, () =>
		f.pass(0, [
			...input,
			{
				role: "user",
				timestamp: start + 9,
				content: [{ type: "text", text: "NEW TAIL" }],
			},
		]),
	);
	const logs = f.logs.join("\n");
	expect(logs).toContain(
		"LKG replay before writer retries not sent: lkg-reasoning-prefix-changed",
	);
	expect(logs).not.toContain("LKG replay served");
	// The pass got the writer and sent the drop itself (its own release of
	// the reasoning behind it is the drop lane's).
	expect(contentText(rowAt(out, 1))).toMatch(/\[dropped §\d+§\]$/);
	cleanup();
});

test("a held tag-identity replay matches stored drops by message address only, and is not resent when one cannot be attributed", async () => {
	const session = "rich-replay-held-address";
	const input = [rich(1, "KEEP"), rich(3, "DROPPED")];
	const f = fixture(session, input, opus, {}, true);
	const served = await f.pass(0, input);
	const dropped = tagOf(f, session, 3);
	updateTagStatus(f.db, session, dropped.tagNumber, "dropped");
	const ids = (withDroppedId: boolean) =>
		served.map((message) =>
			message.timestamp === start + 1 ||
			(withDroppedId && message.timestamp === start + 3)
				? `entry-${String(message.timestamp)}`
				: null,
		);
	const replay = (withDroppedId: boolean) =>
		applyPiStoredStateToReplay({
			db: f.db,
			sessionId: session,
			messages: structuredClone(served),
			entryIds: ids(withDroppedId),
			model: opus,
			flushedToolTags: undefined,
			byAddress: true,
			cause: undefined,
		});
	// The dropped row carries its tag number in its text, but without its
	// entry id it has no address: the number alone names no message here.
	expect(contentText(rowAt(served, 3))).toContain(`§${dropped.tagNumber}§`);
	expect(() => replay(false)).toThrow(PiReplayUnattributedDropError);
	// With its address the drop is brought in.
	const messages = structuredClone(served);
	const result = applyPiStoredStateToReplay({
		db: f.db,
		sessionId: session,
		messages,
		entryIds: ids(true),
		model: opus,
		flushedToolTags: undefined,
		byAddress: true,
		cause: undefined,
	});
	expect(result.changed).toBe(true);
	expect(contentText(rowAt(messages, 3))).toMatch(/\[dropped §\d+§\]$/);
	expect(hostText(rowAt(messages, 3))).toBe(contentText(rowAt(messages, 3)));
	expect(contentText(rowAt(messages, 1))).toContain("KEEP");
});

test("a resent request removes signed thinking behind a row whose drop it brought in, for that request only", () => {
	const messages = (): Message[] => [
		{
			role: "user",
			timestamp: start + 1,
			content: [{ type: "text", text: "[dropped §1§]" }],
			richText: ["THE DROPPED TEXT"],
		},
		assistantMessage("answer", start + 2, {
			api: opus.api,
			provider: opus.provider,
			model: opus.id,
			content: [
				{ type: "thinking", thinking: "reason", thinkingSignature: "sig" },
				{ type: "text", text: "answer" },
			],
		}) as Message,
	];
	const bound = messages();
	expect(
		finishPiRichTextReplay({
			messages: bound,
			provider: opus.provider,
			model: opus.id,
		}),
	).toEqual({ rows: 1, released: true });
	expect("richText" in (bound[0] as Message)).toBe(false);
	expect(JSON.stringify(bound[1])).not.toContain("reason");
	// A model whose thinking is not bound to the bytes in front keeps it.
	const unbound = messages();
	expect(
		finishPiRichTextReplay({
			messages: unbound,
			provider: "openai",
			model: "gpt-5",
		}),
	).toEqual({ rows: 1, released: false });
	expect(JSON.stringify(unbound[1])).toContain("reason");
});

test("a stored drop of a message without an entry id is placed by its timestamp and role, and stops a resent request only when that is ambiguous", async () => {
	const session = "rich-replay-fallback-address";
	const offBranch = rich(3, "NOT ON THE BRANCH");
	const input = [rich(1, "KEEP"), offBranch, rich(5, "LATEST")];
	const f = fixture(session, input, opus, {}, true);
	const served = await f.pass(0, input, opus, undefined, {
		onBranch: (message) => message.timestamp !== start + 3,
	});
	const tag = getTagsBySession(f.db, session).find(
		(row) =>
			row.type === "message" &&
			row.messageId.startsWith("pi-msg-") &&
			row.messageId.includes(`-${start + 3}-user`),
	);
	if (!tag) throw new Error("the row off the branch has no temporary tag id");
	updateTagStatus(f.db, session, tag.tagNumber, "dropped");
	const replay = (messages: Message[]) =>
		applyPiStoredStateToReplay({
			db: f.db,
			sessionId: session,
			messages,
			entryIds: messages.map((message) =>
				message.timestamp === start + 1 || message.timestamp === start + 5
					? `entry-${String(message.timestamp)}`
					: null,
			),
			model: opus,
			flushedToolTags: undefined,
			cause: undefined,
		});
	// Exactly one message with that timestamp and role: placed there. Its tag
	// label is taken off, so no number in the text can place the drop.
	const placed = structuredClone(served);
	const unlabelled = rowAt(placed, 3);
	unlabelled.content = [
		{ type: "text", text: contentText(unlabelled).replace(/^§\d+§ /, "") },
	];
	unlabelled.richText = [contentText(unlabelled)];
	expect(contentText(unlabelled)).toBe("NOT ON THE BRANCH");
	expect(replay(placed).changed).toBe(true);
	expect(contentText(rowAt(placed, 3))).toMatch(/\[dropped §\d+§\]$/);
	expect(hostText(rowAt(placed, 3))).toBe(contentText(rowAt(placed, 3)));
	// Not in the saved request: nothing to do.
	const without = structuredClone(served).filter(
		(message) => message.timestamp !== start + 3,
	);
	expect(() => replay(without)).not.toThrow();
	// Two messages with that timestamp and role: the drop cannot be placed.
	const twice = structuredClone(served);
	twice.splice(twice.indexOf(rowAt(twice, 3)), 0, structuredClone(offBranch));
	expect(() => replay(twice)).toThrow(PiReplayUnattributedDropError);
});

test("a resent copy of a saved request that is not the newest one captured, or behind which a turn was answered, goes out without signed thinking", async () => {
	const session = "rich-replay-superseded";
	const input: Message[] = [
		rich(1, "ONE"),
		assistantMessage("answer", start + 2, {
			api: opus.api,
			provider: opus.provider,
			model: opus.id,
			usage: heavyReasoningUsage(),
			content: [
				{ type: "thinking", thinking: "reason", thinkingSignature: "sig" },
				{ type: "text", text: "answer" },
			],
		}) as Message,
		rich(3, "TWO"),
	];
	const f = fixture(session, input, opus, {}, true);
	expect(settledStore.recordPiRichTextRowsSettledAt(f.db, session, 1)).toBe(
		true,
	);
	await f.pass(0, input.slice(0, 1));
	const served = await f.pass(0, input);
	const hasThinking = (messages: Message[]) =>
		JSON.stringify(messages).includes('"thinking"');
	expect(hasThinking(served)).toBe(true);
	const replay = (tail: Message[] = []) => {
		const messages = [...structuredClone(served), ...tail];
		const result = applyPiStoredStateToReplay({
			db: f.db,
			sessionId: session,
			messages,
			entryIds: messages.map((message) =>
				typeof message.timestamp === "number" && message.timestamp > start
					? `entry-${String(message.timestamp)}`
					: null,
			),
			model: opus,
			flushedToolTags: undefined,
			cause: undefined,
		});
		return { messages, result };
	};
	// The newest saved request: its reasoning is kept, also behind the reply
	// to it.
	const answer = (stamp: number) =>
		assistantMessage("later", stamp, {
			api: opus.api,
			provider: opus.provider,
			model: opus.id,
			usage: heavyReasoningUsage(),
			content: [
				{ type: "thinking", thinking: "later", thinkingSignature: `s${stamp}` },
				{ type: "text", text: "later" },
			],
		}) as Message;
	expect(hasThinking(replay().messages)).toBe(true);
	expect(
		replay([answer(start + 4), rich(5, "THREE")]).result.thinkingReleased,
	).toBe(false);
	const twoTurns = [
		answer(start + 4),
		rich(5, "THREE"),
		answer(start + 6),
		rich(7, "FOUR"),
	];
	// This process knows of its own resent requests (it has a record of what
	// it sent), so a further answered turn is its own concern.
	expect(replay(twoTurns).result.thinkingReleased).toBe(false);
	// A process with no record yet (it just started): a turn answered after
	// that reply was answered behind a request that was not captured (a resent
	// one, possibly by another process); nothing in this copy vouches for it.
	forgetPiRichTextSettleStateForTests(f.db);
	expect(
		replay([
			answer(start + 4),
			rich(5, "THREE"),
			answer(start + 6),
			rich(7, "FOUR"),
		]).result.thinkingReleased,
	).toBe(true);
	// Another process captured a newer saved request; this process still
	// holds its own older copy in memory.
	f.db
		.prepare(
			"UPDATE lkg_slots SET captured_at = captured_at + 1 WHERE session_id = ?",
		)
		.run(session);
	const newer = replay();
	expect(newer.result.thinkingReleased).toBe(true);
	expect(hasThinking(newer.messages)).toBe(false);
	// Another process cleared the saved request (a provider rejection of its
	// reasoning, say).
	f.db.prepare("DELETE FROM lkg_slot_chunks WHERE session_id = ?").run(session);
	f.db.prepare("DELETE FROM lkg_slots WHERE session_id = ?").run(session);
	expect(hasThinking(replay().messages)).toBe(false);
});

test("while tag numbers are being repaired, a stored drop is matched by its own message address, never by a number it shares", () => {
	const transcript = {
		messages: [
			{
				info: { id: "entry-a" },
				parts: [{ kind: "text", getText: () => "§5§ text of a" }],
			},
		],
	} as never;
	const tag = (messageId: string) =>
		({
			tagNumber: 5,
			type: "message",
			status: "dropped",
			messageId,
			toolOwnerMessageId: null,
		}) as never;
	const own = tag("entry-a:p0");
	// Another message's tag that carries the same number during the repair.
	const other = tag("entry-gone:p0");
	expect(
		projectPiReplayDrops(transcript, [own, other], { byAddress: true }),
	).toEqual([own]);
	// Outside a repair the number in the text matches every row with it.
	expect(projectPiReplayDrops(transcript, [own, other])).toEqual([own, other]);
});

/*
 * Every resend that goes out without kept signed reasoning changes bytes the
 * provider has cached, and records that as a cache-rewriting decision, as a
 * pass that changes cached bytes does. One test per resend path; each uses a
 * copy of the saved request that another process superseded (the store's
 * saved request was captured later), which is resent without reasoning.
 */
const reasoned = (stamp: number, signature: string): Message =>
	assistantMessage("answer", stamp, {
		api: opus.api,
		provider: opus.provider,
		model: opus.id,
		usage: heavyReasoningUsage(),
		content: [
			{ type: "thinking", thinking: "reason", thinkingSignature: signature },
			{ type: "text", text: "answer" },
		],
	}) as Message;
const tail: Message = {
	role: "user",
	timestamp: start + 9,
	content: [{ type: "text", text: "NEW TAIL" }],
};
const hasThinking = (messages: readonly Message[]) =>
	JSON.stringify(messages).includes('"thinking"');

async function supersededCopy(name: string) {
	const { dir, cleanup } = createTestTempDir(`${name}-`);
	const path = join(dir, "context.db");
	const session = name;
	const input = [rich(1, "ONE"), reasoned(start + 2, "sig"), rich(3, "TWO")];
	const f = fixture(session, input, opus, {}, true, path);
	expect(settledStore.recordPiRichTextRowsSettledAt(f.db, session, 1)).toBe(
		true,
	);
	await f.pass(0, input.slice(0, 1));
	expect(hasThinking(await f.pass(0, input))).toBe(true);
	// Another process captures a newer saved request on its own connection.
	const other = new Database(path);
	other
		.prepare(
			"UPDATE lkg_slots SET captured_at = captured_at + 1 WHERE session_id = ?",
		)
		.run(session);
	closeQuietly(other);
	return { f, path, session, input, cleanup };
}

/** Rewrite decisions recorded for `session` by a resend while `run` runs. */
async function resendDecisions<T>(session: string, run: () => Promise<T>) {
	const record = spyOn(decisionLog, "recordPendingPiTransformDecision");
	try {
		const out = await run();
		const decisions = record.mock.calls.filter(
			([id, decision]) =>
				id === session &&
				decision.bustedThisPass &&
				decision.decision === "unknown",
		);
		return { out, decisions: decisions.length };
	} finally {
		record.mockRestore();
	}
}

const REWRITE_LINE =
	"goes out without kept signed reasoning; the provider cache is rewritten from the first removed block";

test("a writer-admission resend that goes out without kept reasoning reports the cache rewrite", async () => {
	const s = await supersededCopy("rich-resend-report-admission");
	try {
		const { out, decisions } = await resendDecisions(s.session, () =>
			underWriterLock(s.f, s.path, () => s.f.pass(0, [...s.input, tail])),
		);
		const logs = s.f.logs.join("\n");
		expect(logs).toContain("LKG replay served");
		expect(hasThinking(out)).toBe(false);
		expect(logs).toContain(`resent request (writer admission) ${REWRITE_LINE}`);
		expect(decisions).toBe(1);
	} finally {
		s.cleanup();
	}
});

test("a held tag-identity resend that goes out without kept reasoning reports the cache rewrite", async () => {
	const s = await supersededCopy("rich-resend-report-held");
	try {
		queuePiIdentityRebuild(s.f.db, s.session, {
			key: "held-resend-report",
			kept: tagOf(s.f, s.session, 1).tagNumber,
			removed: [],
			kind: "message",
		});
		// The held replay runs on a pass that keeps signed thinking: an active
		// tool turn whose reply reasoned.
		const turn: Message[] = [
			assistantMessage("calling", start + 4, {
				api: opus.api,
				provider: opus.provider,
				model: opus.id,
				usage: heavyReasoningUsage(),
				stopReason: "toolUse",
				content: [
					{ type: "thinking", thinking: "turn", thinkingSignature: "turn-sig" },
					{ type: "toolCall", id: "call-held", name: "read", arguments: {} },
				],
			}) as Message,
			{
				role: "toolResult",
				timestamp: start + 5,
				toolCallId: "call-held",
				toolName: "read",
				content: [{ type: "text", text: "ok" }],
				isError: false,
			},
		];
		const { out, decisions } = await resendDecisions(s.session, () =>
			s.f.pass(0, [...s.input, ...turn]),
		);
		const logs = s.f.logs.join("\n");
		expect(logs).toContain("replaying the served prefix");
		expect(hasThinking(out)).toBe(false);
		expect(logs).toContain(
			`resent request (held tag-identity repair) ${REWRITE_LINE}`,
		);
		expect(decisions).toBe(1);
	} finally {
		s.cleanup();
	}
});

test("a failed pass's resend that goes out without kept reasoning reports the cache rewrite; one that keeps it reports none", async () => {
	const s = await supersededCopy("rich-resend-report-failed");
	try {
		s.f.failNextAfterPipeline();
		const { out, decisions } = await resendDecisions(s.session, () =>
			s.f.pass(0, [...s.input, tail]),
		);
		const logs = s.f.logs.join("\n");
		expect(logs).toContain("LKG replay served");
		expect(hasThinking(out)).toBe(false);
		expect(logs).toContain(`resent request (failed pass) ${REWRITE_LINE}`);
		expect(decisions).toBe(1);
	} finally {
		s.cleanup();
	}
	// The same resend from the newest saved request keeps its reasoning and
	// reports nothing.
	const { dir, cleanup } = createTestTempDir("rich-resend-report-kept-");
	const session = "rich-resend-report-kept";
	const input = [rich(1, "ONE"), reasoned(start + 2, "sig"), rich(3, "TWO")];
	const f = fixture(session, input, opus, {}, true, join(dir, "context.db"));
	try {
		expect(settledStore.recordPiRichTextRowsSettledAt(f.db, session, 1)).toBe(
			true,
		);
		await f.pass(0, input.slice(0, 1));
		await f.pass(0, input);
		f.failNextAfterPipeline();
		const { out, decisions } = await resendDecisions(session, () =>
			f.pass(0, [...input, tail]),
		);
		expect(f.logs.join("\n")).toContain("LKG replay served");
		expect(hasThinking(out)).toBe(true);
		expect(f.logs.join("\n")).not.toContain(REWRITE_LINE);
		expect(decisions).toBe(0);
	} finally {
		cleanup();
	}
});

// A saved request that an older build captured can still hold the rich copy
// of a row it sent as a drop placeholder. While the store cannot be read the
// request goes out as saved, but the rich copy is removed first, or the host
// would build the row from it and send the dropped text.
test("a resend while the store cannot be read removes the rich copy of a row its saved request sent dropped, and reports the rewrite", async () => {
	const { dir, cleanup } = createTestTempDir("rich-resend-unreadable-copy-");
	const path = join(dir, "context.db");
	const session = "rich-resend-unreadable-copy";
	const input = [
		rich(1, "OLD DROPPED TEXT"),
		reasoned(start + 2, "sig"),
		rich(3, "TWO"),
	];
	const f = fixture(session, input, opus, {}, true, path);
	try {
		expect(settledStore.recordPiRichTextRowsSettledAt(f.db, session, 1)).toBe(
			true,
		);
		await f.pass(0, input.slice(0, 1));
		await f.pass(0, input);
		const slot = getSlot(session);
		if (!slot) throw new Error("missing slot");
		const number = tagOf(f, session, 1).tagNumber;
		const saved = JSON.parse(slot.jsonPrefix) as Message[];
		const row = rowAt(saved, 1);
		row.content = [{ type: "text", text: `[dropped §${number}§]` }];
		row.richText = ["OLD DROPPED TEXT"];
		expect(
			captureSlot(session, { ...slot, jsonPrefix: JSON.stringify(saved) }),
		).toBe(true);
		const read = tagSnapshot.getPiPassTagSnapshotView;
		const unreadable = spyOn(
			tagSnapshot,
			"getPiPassTagSnapshotView",
		).mockImplementation((db, id) => {
			if ((new Error().stack ?? "").includes("applyPiStoredStateToReplay"))
				throw new Error("disk I/O error");
			return read(db, id);
		});
		let result: Awaited<ReturnType<typeof resendDecisions<Message[]>>>;
		try {
			result = await resendDecisions(session, () =>
				underWriterLock(f, path, () => f.pass(0, [...input, tail])),
			);
		} finally {
			unreadable.mockRestore();
		}
		const logs = f.logs.join("\n");
		expect(logs).toContain(
			"resending the saved request as this process saved it",
		);
		expect(logs).toContain("LKG replay served");
		const sent = rowAt(result.out, 1);
		expect("richText" in sent).toBe(false);
		expect(hostText(sent)).toBe(`[dropped §${number}§]`);
		expect(JSON.stringify(result.out)).not.toContain("OLD DROPPED TEXT");
		expect(hasThinking(result.out)).toBe(false);
		expect(logs).toContain(`resent request (writer admission) ${REWRITE_LINE}`);
		expect(result.decisions).toBe(1);
	} finally {
		cleanup();
	}
});

/*
 * A process's copy of the saved request is stale when the store's saved
 * request differs from it in any of its capture fields. Two processes can
 * capture in the same millisecond, so the capture sequence and the row
 * version are compared too. Each test writes the newer capture on a second
 * connection to the same store file, as another process would.
 */
for (const field of ["capture_sequence", "row_version"] as const)
	test(`a saved request captured by another connection in the same millisecond (a newer ${field}) makes this process's copy stale`, async () => {
		const { dir, cleanup } = createTestTempDir(`rich-replay-${field}-`);
		const path = join(dir, "context.db");
		const session = `rich-replay-${field}`;
		const input = [rich(1, "ONE"), reasoned(start + 2, "sig"), rich(3, "TWO")];
		const f = fixture(session, input, opus, {}, true, path);
		try {
			expect(settledStore.recordPiRichTextRowsSettledAt(f.db, session, 1)).toBe(
				true,
			);
			await f.pass(0, input.slice(0, 1));
			const served = await f.pass(0, input);
			const replay = () => {
				const messages = structuredClone(served);
				const result = applyPiStoredStateToReplay({
					db: f.db,
					sessionId: session,
					messages,
					entryIds: messages.map((message) =>
						typeof message.timestamp === "number" && message.timestamp > start
							? `entry-${String(message.timestamp)}`
							: null,
					),
					model: opus,
					flushedToolTags: undefined,
					cause: undefined,
				});
				return { messages, result };
			};
			expect(replay().result.thinkingReleased).toBe(false);
			const other = new Database(path);
			try {
				other
					.prepare(
						`UPDATE lkg_slots SET ${field} = COALESCE(${field}, 0) + 1 WHERE session_id = ?`,
					)
					.run(session);
			} finally {
				closeQuietly(other);
			}
			const stale = replay();
			expect(stale.result.thinkingReleased).toBe(true);
			expect(hasThinking(stale.messages)).toBe(false);
		} finally {
			cleanup();
		}
	});
