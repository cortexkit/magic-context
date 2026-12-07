import { afterEach, expect, spyOn, test } from "bun:test";
import { join } from "node:path";
import * as settledStore from "@magic-context/core/features/magic-context/pi-rich-text-settled-at";
import * as storage from "@magic-context/core/features/magic-context/storage";
import {
	getTagsBySession,
	queuePendingOp,
} from "@magic-context/core/features/magic-context/storage";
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
import {
	contentText,
	hostText,
	hostView,
} from "./__tests__/rich-text-host-view";
import { observePiWriterAdmission } from "./pi-writer-admission-test-support";
import * as recovery from "./provider-error-recovery-pi";
import { assistantMessage, heavyReasoningUsage } from "./test-utils.test";

/*
 * Three sequences in which dropped text or signed thinking reached the model
 * although the generated sequence test was green, each through the real
 * handler and the real request check over the rows Oh My Pi builds:
 * - a dropped message with an image whose own text quotes a drop placeholder;
 * - a rich row sent twice in Oh My Pi's own form with different bytes;
 * - a second, already warm process that resends its older saved request
 *   while another connection holds the store's writer lock, after a drop.
 */

afterEach(runCleanups);

const start = 1_800_000_000_000;
const png = { type: "image", mimeType: "image/png", data: "AAAA" };
const thinkingOf = (messages: Message[]) =>
	messages.flatMap((message) =>
		message.role === "assistant" && Array.isArray(message.content)
			? (message.content as { type: string; thinking?: string }[])
					.filter((part) => part.type === "thinking")
					.map((part) => part.thinking)
			: [],
	);
const reply = (stamp: number, signature: string): Message =>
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
const rowAt = (messages: Message[], stamp: number): Message => {
	const row = messages.find((message) => message.timestamp === stamp);
	if (!row) throw new Error(`missing row ${stamp}`);
	return row;
};
const messageTag = (f: ReturnType<typeof fixture>, session: string) => {
	const tag = getTagsBySession(f.db, session).find(
		(row) =>
			row.type === "message" && row.messageId.startsWith(`entry-${start + 1}`),
	);
	if (!tag) throw new Error("missing message tag");
	return tag;
};

test("a dropped message with an image whose own text quotes a drop placeholder is sent as its placeholder", async () => {
	const session = "rich-quoted-placeholder-image";
	const needle = "ORIGINAL MARKER that should disappear";
	const text = `Example: [dropped §1§], then ${needle}`;
	const input: Message[] = [
		{
			role: "user",
			timestamp: start + 1,
			content: [{ type: "text", text }, png],
			richText: [text, { type: "image", n: 1, ref: 1, dims: { w: 1, h: 1 } }],
		},
		reply(start + 2, "sig"),
		{
			role: "user",
			timestamp: start + 3,
			content: [{ type: "text", text: "follow up" }],
			richText: ["follow up"],
		},
	];
	const f = fixture(session, input, opus, {}, true);
	await f.pass();
	const tag = messageTag(f, session);
	expect(tag.tagNumber).toBe(1);
	queuePendingOp(f.db, session, tag.tagNumber, "drop");
	await f.flush();
	const output = await f.pass(90);
	const dropped = rowAt(output, start + 1);
	expect(contentText(dropped)).toMatch(/^(?:§1§ )?\[dropped §1§\]$/);
	expect(hostText(dropped)).toBe(contentText(dropped));
	const payload = await f.check(hostView(output));
	expect(payload).toBeDefined();
	expect(JSON.stringify(payload)).not.toContain(needle);
});

test("a rich row sent twice in the host's form with different bytes releases the thinking made behind the first bytes", async () => {
	const session = "rich-host-form-bytes-change";
	const original: Message = {
		role: "user",
		timestamp: start + 1,
		content: [{ type: "text", text: "HOST FORM ONE" }],
		richText: ["HOST FORM ONE"],
	};
	const f = fixture(session, [original], opus, {}, true);
	expect(settledStore.recordPiRichTextRowsSettledAt(f.db, session, 1)).toBe(
		true,
	);
	// Another writer changes the row's list after the pass took its snapshot,
	// so the pass sends the list as it found it: the host's form.
	let live: Message | undefined;
	let mutation: "append" | "replace" = "append";
	const resolveOrder = recovery.resolvePiBindingStripOrder;
	const order = spyOn(
		recovery,
		"resolvePiBindingStripOrder",
	).mockImplementation((args) => {
		if (live)
			live.richText =
				mutation === "append" ? ["HOST FORM ONE", ""] : ["HOST FORM TWO"];
		return resolveOrder(args);
	});
	const layout = {
		idOf: (message: Message) => {
			if (message.timestamp === start + 1) live = message;
			return `entry-${message.timestamp}`;
		},
	};
	let first: Message[];
	let second: Message[];
	try {
		first = await f.pass(0, [original], opus, undefined, layout);
		expect(hostText(rowAt(first, start + 1))).toBe("HOST FORM ONE");
		const stamp = Date.now() + 1_000;
		mutation = "replace";
		second = await f.pass(
			0,
			[
				original,
				reply(stamp, "host-form-signature"),
				{
					role: "user",
					timestamp: stamp + 1,
					content: [{ type: "text", text: "next" }],
				},
			],
			opus,
			undefined,
			layout,
		);
	} finally {
		order.mockRestore();
	}
	expect(hostText(rowAt(second, start + 1))).toBe("HOST FORM TWO");
	expect(await f.check(hostView(second))).toBeDefined();
	// The second request must not carry reasoning signed behind ONE once the
	// row on its wire reads TWO, and it reports the rewrite.
	expect(thinkingOf(second)).not.toContain("reason");
	expect(
		(f.results.at(-1) as { bustedThisPass?: boolean } | undefined)
			?.bustedThisPass,
	).toBe(true);
});

test("stated limit (busy store as a turn begins): a warm process resends its saved copy as it was, with a message dropped since", async () => {
	const admission = observePiWriterAdmission();
	const { dir, cleanup } = createTestTempDir("rich-stale-warm-");
	const path = join(dir, "context.db");
	const session = "rich-stale-warm-admission";
	const rich = (offset: number, text: string): Message => ({
		role: "user",
		timestamp: start + offset,
		content: [{ type: "text", text }],
		richText: [text],
	});
	const input = [rich(1, "STALE DROPPED SECRET"), rich(3, "LATEST")];
	const f = fixture(session, input, opus, {}, true, path);
	const write = spyOn(
		settledStore,
		"recordPiRichTextRowsSettledAt",
	).mockImplementation(() => false);
	let locker: Database | undefined;
	try {
		const oldServed = await f.pass(0, input);
		expect(hostText(rowAt(oldServed, start + 1))).toBe("STALE DROPPED SECRET");
		const oldSlot = getSlot(session);
		if (!oldSlot) throw new Error("missing old slot");
		const tag = messageTag(f, session);
		queuePendingOp(f.db, session, tag.tagNumber, "drop");
		await f.flush();
		const dropped = await f.pass(90, input);
		expect(contentText(rowAt(dropped, start + 1))).toContain("[dropped §");
		// A process already warm on the session still holds this older saved
		// request in memory; the store holds the drop and the newer request.
		expect(captureSlot(session, oldSlot)).toBe(true);
		const raw = [
			...input,
			{
				role: "user",
				timestamp: start + 9,
				content: [{ type: "text", text: "NEW TAIL" }],
			},
		];
		f.db.exec("PRAGMA busy_timeout=0");
		locker = new Database(path);
		locker.exec("BEGIN IMMEDIATE");
		// The fixture writes session meta before each pass; under the held lock
		// only the handler's own writer admission may wait.
		const meta = spyOn(storage, "updateSessionMeta").mockImplementation(
			() => undefined as never,
		);
		let out: Message[];
		try {
			out = await f.pass(0, raw);
		} finally {
			meta.mockRestore();
		}
		expect(f.logs.join("\n")).toContain("LKG replay served");
		expect(await f.check(hostView(out))).toBeDefined();
		// The saved copy byte for byte (it holds no signed thinking to release),
		// with the host's newest message behind it.
		const saved = JSON.parse(oldSlot.jsonPrefix) as Message[];
		expect(JSON.stringify(out.slice(0, saved.length))).toBe(oldSlot.jsonPrefix);
		expect(hostText(rowAt(out, start + 1))).toBe("STALE DROPPED SECRET");
	} finally {
		write.mockRestore();
		if (locker) {
			locker.exec("ROLLBACK");
			closeQuietly(locker);
		}
		admission.restore();
		cleanup();
	}
});

// Oh My Pi wraps a user message whose `steering` flag is set in its
// interjection notice (session/messages.ts in 19.4.3 and 19.4.4), so the flag
// changes the bytes sent for the row: a row whose flag changes between two
// requests is a changed row, and reasoning made behind the first bytes goes.
test("a rich row whose steering flag changes releases the thinking made behind its earlier bytes", async () => {
	const session = "rich-steering-flag-change";
	const image = { type: "image", n: 1, ref: 1, dims: { w: 1, h: 1 } };
	const steered: Message = {
		role: "user",
		timestamp: start + 1,
		content: [{ type: "text", text: "STEERED LOOK" }, png],
		richText: ["STEERED LOOK", image],
		steering: true,
	};
	const f = fixture(session, [steered], opus, {}, true);
	expect(settledStore.recordPiRichTextRowsSettledAt(f.db, session, 1)).toBe(
		true,
	);
	const layout = { idOf: (message: Message) => `entry-${message.timestamp}` };
	const first = await f.pass(0, [steered], opus, undefined, layout);
	expect(rowAt(first, start + 1).steering).toBe(true);
	const stamp = Date.now() + 1_000;
	const { steering: _steering, ...unsteered } = steered;
	const second = await f.pass(
		0,
		[
			unsteered as Message,
			reply(stamp, "steering-signature"),
			{
				role: "user",
				timestamp: stamp + 1,
				content: [{ type: "text", text: "next" }],
			},
		],
		opus,
		undefined,
		layout,
	);
	expect(rowAt(second, start + 1).steering).toBeUndefined();
	expect(thinkingOf(second)).not.toContain("reason");
	expect(
		(f.results.at(-1) as { bustedThisPass?: boolean } | undefined)
			?.bustedThisPass,
	).toBe(true);
});
