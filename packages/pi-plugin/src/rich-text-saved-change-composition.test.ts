import { afterEach, expect, spyOn, test } from "bun:test";
import {
	getTagsBySession,
	queuePendingOp,
} from "@magic-context/core/features/magic-context/storage";
import * as persisted from "@magic-context/core/features/magic-context/storage-meta-persisted";
import { readUnservedRewrite } from "@magic-context/core/features/magic-context/storage-unserved-rewrite";
import * as decisionLog from "@magic-context/core/features/magic-context/transform-decision-log";
import * as logger from "@magic-context/core/shared/logger";
import {
	fixture,
	type Message,
	opus,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import * as recovery from "./provider-error-recovery-pi";
import { assistantMessage, heavyReasoningUsage } from "./test-utils.test";

// Two mechanisms can each make a pass remove every kept signed thinking block
// before its lanes run: the first pass that settles Oh My Pi rich-text rows an
// older build sent in the host's form (rich-text-rows-pi.ts), and a saved
// change that no served request has carried yet (storage-unserved-rewrite.ts,
// for example a /ctx-flush before a restart). When both apply to one pass,
// that pass removes the thinking once, reports one cache rewrite and settles
// the saved change; the request after it is an ordinary cache hit.

afterEach(runCleanups);

const OLD = Date.now() - 3_600_000;
const at = (offset: number) => OLD + offset;
const mention = (n: number) => ({
	type: "mention",
	url: `issue://${n}`,
	category: "vcs",
	label: `#${n}`,
});
const plainRich = (time: number): Message => ({
	role: "user",
	content: [{ type: "text", text: `ASK${time} see issue://${time} now` }],
	richText: [`ASK${time} see `, mention(time), " now"],
	timestamp: time,
});
const reply = (time: number): Message =>
	assistantMessage(`ANSWER${time}`, time, {
		api: opus.api,
		provider: opus.provider,
		model: opus.id,
		usage: heavyReasoningUsage(),
		content: [
			{
				type: "thinking",
				thinking: `THINK${time}`,
				thinkingSignature: `sig${time}`,
			},
			{ type: "text", text: `ANSWER${time}` },
		],
	}) as Message;
const withoutRichText = (messages: Message[]) =>
	messages.map(({ richText: _richText, ...rest }) => rest);
const thinkingOf = (messages: Message[]) =>
	messages.flatMap((message) =>
		message.role === "assistant"
			? (message.content as { type: string; thinking?: string }[])
					.filter((part) => part.type === "thinking")
					.map((part) => part.thinking)
			: [],
	);
// The strips a pass makes for a declared rebuild before its lanes run
// (context-handler.ts, stripForPrefixRewrite): saved, with no report line.
const declaredRebuildStrips = (strips: ReturnType<typeof spyOn>) =>
	strips.mock.calls.filter((call) => {
		const options = call[0] as { persistOnly?: boolean; report?: unknown };
		return options.persistOnly === true && options.report === undefined;
	});
const textOf = (message: Message) =>
	(message.content as { type: string; text?: string }[])
		.filter((part) => part.type === "text")
		.map((part) => part.text)
		.join("");

test("a pass that settles rich rows for the first time and owes a saved change removes kept thinking once and reports one rewrite", async () => {
	const session = "rich-owed-once";
	const messages = [
		plainRich(at(1)),
		reply(at(2)),
		plainRich(at(3)),
		reply(at(4)),
		plainRich(at(5)),
	];
	const f = fixture(session, messages, opus, {}, true);
	// An older build sent these rows in the host's form, and the thinking of
	// both answers was produced behind them.
	await f.pass(0, withoutRichText(messages.slice(0, 3)));
	expect(thinkingOf(await f.pass(0, withoutRichText(messages)))).toEqual([
		`THINK${at(4)}`,
	]);
	// A /ctx-flush saves a drop of the first row, and the process restarts
	// before any request carries it: the change is owed.
	const tag = getTagsBySession(f.db, session).find((row) =>
		row.messageId.startsWith(`entry-${at(1)}`),
	);
	expect(tag).toBeDefined();
	queuePendingOp(f.db, session, tag?.tagNumber as number, "drop");
	await f.flush();
	f.restart();
	expect(readUnservedRewrite(f.db, session).owed).toBe(true);

	const strips = spyOn(recovery, "applyPiProactiveThinkingStrip");
	const decisions = spyOn(decisionLog, "recordPendingPiTransformDecision");
	const lines: string[] = [];
	const sessionLog = logger.sessionLog;
	const logs = spyOn(logger, "sessionLog").mockImplementation(
		(id, ...parts) => {
			lines.push(parts.map(String).join(" "));
			return sessionLog(id, ...parts);
		},
	);
	let out: Message[];
	try {
		out = await f.pass(0);
	} finally {
		logs.mockRestore();
	}
	try {
		// Both mechanisms saw the pass.
		expect(
			lines.some((line) =>
				line.includes(
					"rich text rows: a rich user row stands in front of signed thinking",
				),
			),
		).toBe(true);
		expect(
			lines.some((line) =>
				line.includes("saved change not yet served: rebuilding"),
			),
		).toBe(true);
		// The rich-row release removed every kept block before any lane ran;
		// the owed rebuild found nothing left to remove and made no strip of
		// its own (the pipeline's declared-rebuild strips are the persisting
		// ones).
		expect(declaredRebuildStrips(strips).length).toBe(1);
		expect(thinkingOf(out)).toEqual([]);
		const first = out.find((message) => message.timestamp === at(1)) as Message;
		expect(textOf(first)).toBe(`[dropped §${tag?.tagNumber}§]`);
		expect("richText" in first).toBe(false);
		// One rewrite, reported once, and the saved change is settled.
		expect(
			(f.results.at(-1) as { bustedThisPass?: boolean }).bustedThisPass,
		).toBe(true);
		expect(
			decisions.mock.calls.filter((call) => call[0] === session).length,
		).toBe(1);
		expect(readUnservedRewrite(f.db, session).owed).toBe(false);

		// The next request is an ordinary cache hit: the same bytes, nothing
		// removed, nothing reported.
		strips.mockClear();
		decisions.mockClear();
		const next = await f.pass(0);
		expect(JSON.stringify(next)).toBe(JSON.stringify(out));
		expect(
			(f.results.at(-1) as { bustedThisPass?: boolean }).bustedThisPass,
		).toBe(false);
		expect(declaredRebuildStrips(strips).length).toBe(0);
		expect(decisions.mock.calls.length).toBe(0);
	} finally {
		strips.mockRestore();
		decisions.mockRestore();
	}
});

test("a first settling pass whose removal of kept thinking cannot be saved sends no settled row in front of that thinking", async () => {
	const session = "rich-release-unsaved";
	const messages = [
		plainRich(at(1)),
		reply(at(2)),
		plainRich(at(3)),
		reply(at(4)),
		plainRich(at(5)),
	];
	const f = fixture(session, messages, opus, {}, true);
	await f.pass(0, withoutRichText(messages.slice(0, 3)));
	const older = await f.pass(0, withoutRichText(messages));
	expect(thinkingOf(older)).toEqual([`THINK${at(4)}`]);
	// The release must save its removal before any lane runs; here every
	// such write fails.
	const writes = spyOn(
		persisted,
		"addMergedReasoningStrippedIds",
	).mockImplementation(() => {
		throw new Error("disk I/O error");
	});
	let out: Message[] | undefined;
	try {
		out = await f.pass(0);
	} catch {
		out = undefined;
	} finally {
		writes.mockRestore();
	}
	// Refused, or the request the older build sent (its rows as Oh My Pi
	// held them) resent with the thinking produced behind them; never the
	// settled rows in front of that thinking.
	if (out && thinkingOf(out).length > 0) {
		const row = (list: Message[], time: number) =>
			JSON.stringify(list.find((message) => message.timestamp === time));
		expect(row(out, at(1))).toBe(row(older, at(1)));
		expect(row(out, at(3))).toBe(row(older, at(3)));
	}
});
