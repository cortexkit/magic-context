import { Database as NativeDatabase } from "bun:sqlite";
import { afterEach, expect, spyOn, test } from "bun:test";
import { join } from "node:path";
import * as messageIndex from "@magic-context/core/features/magic-context/message-index-async";
import * as settledStore from "@magic-context/core/features/magic-context/pi-rich-text-settled-at";
import {
	getTagsBySession,
	queuePendingOp,
} from "@magic-context/core/features/magic-context/storage";
import * as decisionLog from "@magic-context/core/features/magic-context/transform-decision-log";
import * as warmup from "@magic-context/core/hooks/magic-context/raw-ordinal-warmup";
import * as sqlite from "@magic-context/core/shared/sqlite";
import { createTestTempDir } from "@magic-context/core/shared/test-temp-dir";
import {
	fixture,
	type Message,
	opus,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import { underWriterLock } from "./__tests__/pi-writer-lock.fixture";
import { contentText } from "./__tests__/rich-text-host-view";
import { observePiWriterAdmission } from "./pi-writer-admission-test-support";
import { forgetPiRichTextSettleStateForTests } from "./rich-text-settle-time-pi";
import { assistantMessage, heavyReasoningUsage } from "./test-utils.test";

// A request resent while the store is busy goes out as this process's saved
// copy of the last request. A failed pass's resend, in between, brings that
// copy up to the store's drops, so the model answers behind a dropped
// message's placeholder, and that answer's signed reasoning is bound to it.
// A later busy-store resend of the copy (which still holds the message's
// text) must not carry that reasoning: in a session with rich-text rows it
// goes out without signed thinking (resend-copy-state-pi.ts). After a restart
// the process has no record of what it sent, and the older rule for a copy
// answered behind a request it did not capture covers the same case.

afterEach(runCleanups);

const start = 1_800_000_000_000;
const PLACEHOLDER = /^\[dropped §\d+§\]$/;
const rich = (offset: number, text: string): Message => ({
	role: "user",
	timestamp: start + offset,
	content: [{ type: "text", text }],
	richText: [text],
});
const reasoned = (offset: number, signature: string): Message =>
	assistantMessage(`answer ${offset}`, start + offset, {
		api: opus.api,
		provider: opus.provider,
		model: opus.id,
		usage: heavyReasoningUsage(),
		content: [
			{ type: "thinking", thinking: "reason", thinkingSignature: signature },
			{ type: "text", text: `answer ${offset}` },
		],
	}) as Message;
const signaturesAfter = (messages: readonly Message[], index: number) =>
	messages
		.slice(index + 1)
		.flatMap((message) =>
			message.role === "assistant" && Array.isArray(message.content)
				? (message.content as Message[]).flatMap((part) =>
						part.type === "thinking" ? [part.thinkingSignature] : [],
					)
				: [],
		);

test("writer lock waits for the previous Pi pass's incremental FTS transaction", async () => {
	const { dir, cleanup } = createTestTempDir("rich-resend-index-commit-");
	const path = join(dir, "context.db");
	const session = "rich-resend-index-commit";
	const input = [rich(1, "FIRST QUESTION")];
	const f = fixture(session, input, opus, {}, true, path);
	const commitGate = new SharedArrayBuffer(2 * Int32Array.BYTES_PER_ELEMENT);
	const gate = new Int32Array(commitGate);
	const startWorker = warmup.runSessionWarmupWorker;
	let indexing: ReturnType<typeof startWorker> | undefined;
	// Give the incremental job an unindexed row even if reconciliation runs first.
	const reconcile = spyOn(
		messageIndex,
		"scheduleReconciliation",
	).mockImplementation(() => {});
	const worker = spyOn(warmup, "runSessionWarmupWorker").mockImplementation(
		(input, options) => {
			if (input.sessionId !== session || !input.indexMessage)
				return startWorker(input, options);
			const job = { ...input, commitGate };
			indexing = startWorker(job, {
				...options,
				entry: new URL(
					"./__tests__/pause-index-commit-worker-test-support.ts",
					import.meta.url,
				),
			});
			return indexing;
		},
	);
	const releaseCommit = () => {
		Atomics.store(gate, 1, 1);
		Atomics.notify(gate, 1);
	};
	try {
		await f.pass(0, input);
		const started = Atomics.waitAsync(gate, 0, 0, 5_000);
		if (started.async) expect(await started.value).toBe("ok");
		expect(Atomics.load(gate, 0)).toBe(1);
		const held = underWriterLock(f.db, path, async () => "acquired");
		// Without foreground admission, BEGIN IMMEDIATE runs while COMMIT is still paused.
		queueMicrotask(releaseCommit);
		expect(await held).toBe("acquired");
		expect(await indexing).toMatchObject({ inserted: true });
	} finally {
		releaseCommit();
		await indexing;
		worker.mockRestore();
		reconcile.mockRestore();
		cleanup();
	}
});

test("a failed test writer lock restores admission before the next Pi pass", async () => {
	const { dir, cleanup } = createTestTempDir("rich-resend-lock-cleanup-");
	const path = join(dir, "context.db");
	const input = [rich(1, "FIRST QUESTION")];
	const f = fixture("rich-resend-lock-cleanup", input, opus, {}, true, path);
	const blocker = new sqlite.Database(path);
	const nativeExec = NativeDatabase.prototype.exec;
	const nativePrepare = NativeDatabase.prototype.prepare;
	f.db.exec("PRAGMA busy_timeout=37");
	try {
		blocker.exec("BEGIN IMMEDIATE");
		const run = () => Promise.reject(new Error("pass should not start"));
		await expect(underWriterLock(f.db, path, run)).rejects.toThrow(
			"database is locked",
		);
		blocker.exec("ROLLBACK");
		// Installing a fresh observer must not wrap a spy left by the failed acquisition.
		await underWriterLock(f.db, path, async () => {});
		expect(NativeDatabase.prototype.exec).toBe(nativeExec);
		expect(NativeDatabase.prototype.prepare).toBe(nativePrepare);
		expect(f.db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 37 });
		expect(await f.pass(0, input)).toBeDefined();
	} finally {
		blocker.close();
		cleanup();
	}
});

test("Pi writer admission refuses to wrap a leaked spy", () => {
	const admission = observePiWriterAdmission();
	try {
		expect(observePiWriterAdmission).toThrow(
			"Leaked withAsyncPrivilegedWriter spy",
		);
	} finally {
		admission.restore();
	}
});

/**
 * The sequence: a served request; a drop of the newest row and a failed pass
 * whose resend sends that row's placeholder; an answer behind it; then a turn
 * that meets a busy store. Returns that turn's request.
 */
async function sequence(session: string, restartBeforeBusyTurn: boolean) {
	const { dir, cleanup } = createTestTempDir("rich-resend-copy-");
	const path = join(dir, "context.db");
	const first: Message[] = [
		rich(1, "FIRST QUESTION"),
		reasoned(2, "sig-a"),
		rich(3, "THIRD ROW TEXT"),
	];
	const f = fixture(session, first, opus, {}, true, path);
	try {
		// A settle time in the past, so passes keep the signed blocks.
		expect(settledStore.recordPiRichTextRowsSettledAt(f.db, session, 1)).toBe(
			true,
		);
		await f.pass(0, first.slice(0, 1));
		await f.pass(0, first);
		// The newest row is dropped, and the next pass fails after its
		// pipeline: its resend brings the saved copy up to that drop.
		const tag = getTagsBySession(f.db, session).find((row) =>
			row.messageId.startsWith(`entry-${start + 3}:`),
		);
		if (!tag) throw new Error("missing tag of row 3");
		queuePendingOp(f.db, session, tag.tagNumber, "drop");
		await f.flush();
		const withTail = [...first, rich(5, "FIFTH")];
		f.failNextAfterPipeline();
		const resent = await f.pass(0, withTail);
		expect(f.logs.join("\n")).toContain("LKG replay served");
		const third = resent.find((row) => row.timestamp === start + 3);
		expect(contentText(third as Message)).toMatch(PLACEHOLDER);
		// The model answers behind that request.
		const answered = [...withTail, reasoned(6, "sig-b"), rich(7, "SEVENTH")];
		if (restartBeforeBusyTurn) {
			f.restart();
			forgetPiRichTextSettleStateForTests(f.db);
		}
		const record = spyOn(decisionLog, "recordPendingPiTransformDecision");
		let out: Message[] | undefined;
		try {
			out = await underWriterLock(f.db, path, () => f.pass(0, answered));
		} finally {
			record.mockRestore();
		}
		return { out, logs: f.logs.join("\n"), rewrites: record.mock.calls.length };
	} finally {
		cleanup();
	}
}

/** No signed block stands behind the dropped row's text. */
function expectNoReasoningBehindText(out: readonly Message[]) {
	const index = out.findIndex((row) => row.timestamp === start + 3);
	const row = out[index] as Message;
	if (!PLACEHOLDER.test(contentText(row)))
		expect(signaturesAfter(out, index)).toEqual([]);
}

test("a busy-store resend after a failed pass's resend sent other bytes leaves the reasoning made behind them out", async () => {
	const { out, logs } = await sequence("rich-resend-copy-other-bytes", false);
	// The copy went out as saved, with the row's text, and without the
	// reasoning made behind its placeholder.
	expect(logs).toContain(
		"TRANSIENT STORAGE FAILURE SQLITE_BUSY: LKG replay served",
	);
	const third = out?.find((row) => row.timestamp === start + 3);
	expect(contentText(third as Message)).toContain("THIRD ROW TEXT");
	expectNoReasoningBehindText(out as Message[]);
	expect(signaturesAfter(out as Message[], -1)).toEqual([]);
});

test("the same sequence with a restart before the busy turn: the restarted process sends no reasoning behind the dropped row's text either", async () => {
	const { out } = await sequence("rich-resend-copy-restart", true);
	expectNoReasoningBehindText(out as Message[]);
});

test("two busy-store resends in a row with nothing served in between keep the reasoning", async () => {
	const { dir, cleanup } = createTestTempDir("rich-resend-copy-twice-");
	const path = join(dir, "context.db");
	const session = "rich-resend-copy-twice";
	const first: Message[] = [
		rich(1, "FIRST QUESTION"),
		reasoned(2, "sig-a"),
		rich(3, "THIRD ROW TEXT"),
	];
	const f = fixture(session, first, opus, {}, true, path);
	try {
		expect(settledStore.recordPiRichTextRowsSettledAt(f.db, session, 1)).toBe(
			true,
		);
		await f.pass(0, first.slice(0, 1));
		await f.pass(0, first);
		const once = [...first, reasoned(4, "sig-b"), rich(5, "FIFTH")];
		const out1 = await underWriterLock(f.db, path, () => f.pass(0, once));
		expect(signaturesAfter(out1, -1)).toEqual(["sig-a", "sig-b"]);
		const twice = [...once, reasoned(6, "sig-c"), rich(7, "SEVENTH")];
		const out2 = await underWriterLock(f.db, path, () => f.pass(0, twice));
		expect(
			f.logs.filter((line) => line.includes("LKG replay served")).length,
		).toBe(2);
		expect(signaturesAfter(out2, -1)).toEqual(["sig-a", "sig-b", "sig-c"]);
	} finally {
		cleanup();
	}
});
