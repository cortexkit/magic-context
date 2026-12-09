import { afterEach, beforeEach, describe, expect, spyOn, test } from "bun:test";
import {
	getTagsBySession,
	queuePendingOp,
	updateSessionMeta,
	updateTagStatus,
} from "@magic-context/core/features/magic-context/storage";
import {
	appendAutoSearchHintDecision,
	appendNoteNudgeAnchor,
} from "@magic-context/core/features/magic-context/storage-meta-persisted";
import { estimateTokens } from "@magic-context/core/hooks/magic-context/read-session-formatting";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";
import {
	codex,
	fixture,
	type Message,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import {
	clearContextHandlerSession,
	registerPiContextHandler,
	signalPiPendingMaterialization,
} from "./context-handler";
import * as release from "./rich-text-release-pi";
import {
	assistantMessage,
	assistantToolCall,
	createFakePi,
	createTestDb,
	fakeContext,
	type PiMessage,
	toolResultMessage,
	userMessage,
} from "./test-utils.test";

// Each edit Magic Context makes inside or around a user message, run through
// the real Pi context handler on three forms of the same message: one that
// never had rich text (the control), one whose rich text holds only plain parts
// (the field is deleted, so the host sends content), and one whose rich text
// holds an image the host renders (the list is kept and the plugin's additions
// go around it; edits inside its text are not made).

afterEach(runCleanups);

// The kept-list answer for a row without an entry id is read by the row's
// own `timestamp` and `richText`, which rests on no lane writing either field
// of a user message before the end-of-pass step (drops, then the settle
// step). Every pass of every test in this file (each edit lane on rich rows)
// checks that when that step begins: each row the pass began with still has
// the value it had then.
const realFinish = release.finishPiRichTextRows;
const premiseViolations: string[] = [];
let settledRows = 0;
let settleSpy: ReturnType<typeof spyOn> | undefined;
beforeEach(() => {
	settleSpy = spyOn(release, "finishPiRichTextRows").mockImplementation(
		(args) => {
			args.messages.forEach((message, index) => {
				const id = args.entryIds[index];
				const original = id ? args.snapshot.byEntryId.get(id) : undefined;
				if (!original) return;
				settledRows += 1;
				const row = message as Record<string, unknown>;
				const value = JSON.stringify([
					row.timestamp ?? null,
					row.richText ?? null,
				]);
				if (value !== original.valueKey)
					premiseViolations.push(`${id}: ${original.valueKey} -> ${value}`);
			});
			return realFinish(args);
		},
	);
});
afterEach(() => {
	settleSpy?.mockRestore();
	expect(premiseViolations.splice(0)).toEqual([]);
});

const png = { type: "image", mimeType: "image/png", data: "AAAA" };
const imageAtom = { type: "image", n: 1, ref: 1, dims: { w: 1, h: 1 } };
const imageAtom2 = { type: "image", n: 2, ref: 2, dims: { w: 1, h: 1 } };
const mention = {
	type: "mention",
	url: "issue://9",
	category: "vcs",
	label: "#9",
};

// "atoms": the message's own text stands between two images the host renders,
// so each edit below is also checked against the part of a kept list that lies
// between its first and its last atom.
type Form = "control" | "plain" | "image" | "atoms";
function userOf(form: Form, body: string, time: number, tail = ""): Message {
	const text = `${body}${tail}`;
	if (form === "control")
		return { role: "user", content: [{ type: "text", text }], timestamp: time };
	if (form === "atoms")
		return {
			role: "user",
			content: [{ type: "text", text: `A  ${text}  Z` }, png, png],
			richText: ["A ", imageAtom, ` ${text} `, imageAtom2, " Z"],
			timestamp: time,
		};
	if (form === "plain")
		return {
			role: "user",
			content: [{ type: "text", text: `${body} issue://9${tail}` }],
			richText: tail ? [`${body} `, mention, tail] : [`${body} `, mention],
			timestamp: time,
		};
	return {
		role: "user",
		content: [{ type: "text", text: `${body} ${tail}` }, png],
		richText: tail ? [`${body} `, imageAtom, tail] : [`${body} `, imageAtom],
		timestamp: time,
	};
}
const reply = (time: number, text = `ANSWER${time}`): Message => ({
	role: "assistant",
	content: [{ type: "text", text }],
	api: codex.api,
	provider: codex.provider,
	model: codex.id,
	usage: {
		input: 0,
		output: 0,
		cacheRead: 0,
		cacheWrite: 0,
		totalTokens: 0,
		cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
	},
	stopReason: "stop",
	timestamp: time,
});
const at = (messages: Message[], time: number) =>
	messages.find((message) => message.timestamp === time) as Message;
const texts = (message: Message) =>
	(message.content as { type: string; text?: string }[])
		.filter((part) => part.type === "text")
		.map((part) => part.text ?? "");
// The elements of a list from its first atom to its last, strings between
// them included, as bytes.
const betweenAtoms = (list: unknown) => {
	const parts = Array.isArray(list) ? list : [list];
	const atoms = parts.flatMap((part, index) =>
		typeof part === "string" ? [] : [index],
	);
	return JSON.stringify(parts.slice(atoms[0], (atoms.at(-1) ?? -1) + 1));
};
// A kept list after the pass: the tag in front, the host's list unchanged
// from its first atom to its last.
const expectKeptBetweenAtoms = (out: Message, input: Message) => {
	expect(Array.isArray(out.richText)).toBe(true);
	expect((out.richText as unknown[])[0]).toMatch(/^§\d+§ /);
	expect(betweenAtoms(out.richText)).toBe(betweenAtoms(input.richText));
	expect(betweenAtoms(out.richText)).toContain('"type":"image"');
};

describe("inventory edits on rich user messages, through the pipeline", () => {
	for (const form of ["control", "plain", "image", "atoms"] as const)
		test(`${form}: an appended note nudge and search hint reach the field the host reads`, async () => {
			const messages = [
				userOf(form, "FIRST", 1),
				reply(2),
				userOf(form, "LATEST", 3),
			];
			const session = `rich-append-${form}`;
			const f = fixture(session, messages, codex, {}, true);
			await f.pass();
			const nudge =
				'\n\n<instruction name="deferred_notes">NUDGE</instruction>';
			const hint = "\n\n<ctx-search-hint>\nHINT\n</ctx-search-hint>";
			expect(appendNoteNudgeAnchor(f.db, session, "entry-3", nudge)).toBe(true);
			appendAutoSearchHintDecision(f.db, session, {
				messageId: "entry-1",
				decision: "hint",
				text: hint,
			} as never);
			const out = await f.pass();
			const latest = at(out, 3);
			const first = at(out, 1);
			if (form === "atoms") {
				expectKeptBetweenAtoms(latest, userOf(form, "LATEST", 3));
				expectKeptBetweenAtoms(first, userOf(form, "FIRST", 1));
				expect((latest.richText as unknown[]).at(-1)).toBe(nudge);
				expect((first.richText as unknown[]).at(-1)).toBe(hint);
			} else if (form === "image") {
				expect(latest.richText).toEqual([
					expect.stringMatching(/^§\d+§ $/),
					"LATEST ",
					imageAtom,
					nudge,
				]);
				expect(first.richText).toEqual([
					expect.stringMatching(/^§\d+§ $/),
					"FIRST ",
					imageAtom,
					hint,
				]);
			} else {
				expect("richText" in latest).toBe(false);
				expect(texts(latest).join("")).toMatch(
					/^§\d+§ LATEST.*NUDGE<\/instruction>$/s,
				);
				expect(texts(first).join("")).toContain("HINT");
			}
		});

	for (const form of ["control", "plain", "image", "atoms"] as const)
		test(`${form}: a reminder inside old text is removed, except where the host renders the body`, async () => {
			const reminder = "\n<system-reminder>OLD_REMINDER</system-reminder>";
			const messages = [
				userOf(form, "FIRST", 1, reminder),
				reply(2),
				userOf(form, "SECOND", 3),
				reply(4),
				userOf(form, "LATEST", 5),
			];
			const session = `rich-reminder-${form}`;
			const f = fixture(
				session,
				messages,
				codex,
				{ heuristics: { keepReasoningTokens: 0 } },
				true,
			);
			await f.pass();
			signalPiPendingMaterialization(session);
			const out = await f.pass(90);
			const first = at(out, 1);
			if (form === "atoms") {
				expectKeptBetweenAtoms(first, userOf(form, "FIRST", 1, reminder));
				expect(betweenAtoms(first.richText)).toContain("OLD_REMINDER");
			} else if (form === "image") {
				expect(texts(first).join("")).toContain("OLD_REMINDER");
				expect(first.richText).toEqual([
					expect.stringMatching(/^§\d+§ $/),
					"FIRST ",
					imageAtom,
					reminder,
				]);
			} else {
				expect(texts(first).join("")).not.toContain("OLD_REMINDER");
				expect("richText" in first).toBe(false);
			}
		});

	test("a bare-string list whose content differs is kept: the reminder inside stays and the tag goes in front", async () => {
		const reminder = "\n<system-reminder>OLD_REMINDER</system-reminder>";
		const bare: Message = {
			role: "user",
			content: [{ type: "text", text: ` FIRST${reminder}` }],
			richText: `FIRST${reminder}`,
			timestamp: 1,
		};
		const messages = [
			bare,
			reply(2),
			userOf("control", "SECOND", 3),
			reply(4),
			userOf("control", "LATEST", 5),
		];
		const session = "rich-reminder-bare";
		const f = fixture(
			session,
			messages,
			codex,
			{ heuristics: { keepReasoningTokens: 0 } },
			true,
		);
		await f.pass();
		signalPiPendingMaterialization(session);
		const first = at(await f.pass(90), 1);
		expect(first.richText).toEqual([
			expect.stringMatching(/^§\d+§ $/),
			`FIRST${reminder}`,
		]);
		expect(texts(first).join("")).toContain("OLD_REMINDER");
	});

	for (const form of ["control", "plain", "image", "atoms"] as const)
		test(`${form}: compression of old text skips a message whose body the host renders`, async () => {
			const long =
				"This is a fairly long old user request that the compressor should shorten considerably";
			const turns: Message[] = [
				userOf(form, long, 1),
				reply(
					2,
					"the old answer, also long enough to be compressed by caveman",
				),
			];
			for (let time = 3; time < 40; time += 2)
				turns.push(
					userOf("control", `turn ${time} asks something else entirely`, time),
					reply(time + 1),
				);
			const session = `rich-caveman-${form}`;
			const f = fixture(
				session,
				turns,
				codex,
				{ heuristics: { caveman: { enabled: true, minChars: 20 } } },
				true,
			);
			await f.pass();
			signalPiPendingMaterialization(session);
			const out = await f.pass(90);
			const first = at(out, 1);
			const tag = getTagsBySession(f.db, session).find(
				(row) => row.type === "message" && row.messageId.startsWith("entry-1"),
			);
			if (form === "atoms") {
				expect(tag?.cavemanDepth ?? 0).toBe(0);
				expectKeptBetweenAtoms(first, userOf(form, long, 1));
			} else if (form === "image") {
				expect(tag?.cavemanDepth ?? 0).toBe(0);
				expect(first.richText).toEqual([
					expect.stringMatching(/^§\d+§ $/),
					`${long} `,
					imageAtom,
				]);
			} else {
				expect(tag?.cavemanDepth ?? 0).toBeGreaterThan(0);
				expect(texts(first).join("")).not.toContain(long);
				expect("richText" in first).toBe(false);
			}
		});

	for (const form of ["control", "plain", "image", "atoms"] as const)
		test(`${form}: a time marker goes in front of the field the host reads`, async () => {
			// Hours apart, so the pass writes a time marker in front of the later message.
			const later = 2 * 3_600_000;
			const messages = [
				userOf(form, "FIRST", 1),
				reply(2),
				userOf(form, "LATER", later),
			];
			const out = await fixture(
				`rich-marker-${form}`,
				messages,
				codex,
				{
					injection: { injectionBudgetTokens: 10_000, temporalAwareness: true },
				},
				true,
			).pass();
			const message = at(out, later);
			if (form === "control" || form === "plain") {
				expect("richText" in message).toBe(false);
				expect(texts(message).join("")).toMatch(
					/^§\d+§ <!-- \+[^>]+ -->\nLATER/,
				);
			} else {
				expect((message.richText as unknown[])[0]).toMatch(
					/^§\d+§ <!-- \+[^>]+ -->\n$/,
				);
				if (form === "atoms")
					expectKeptBetweenAtoms(message, userOf(form, "LATER", later));
			}
		});
});

// The processed-image strip, set up as context-handler-processed-images.test.ts
// does: later tool output pushes the old screenshot message out of the
// protected window and a drop advances the watermark past it.
describe("the processed-image strip on a rich user message", () => {
	const shot = () => ({
		type: "image" as const,
		mimeType: "image/png",
		data: "a".repeat(240),
	});
	const payload = (() => {
		let text = "";
		for (let i = 0; estimateTokens(text) < 1_600; i++) text += `token_${i} `;
		return text;
	})();
	for (const form of ["control", "plain", "image", "atoms"] as const)
		test(`${form}: the image leaves and the strip mark reaches the model`, async () => {
			const db = createTestDb();
			const sessionId = `rich-image-strip-${form}`;
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				protectedTags: 0,
				protectedTokens: 4000,
				heuristics: { clearReasoningAge: 999 },
			});
			const handler = fake.handlers.get("context") as (
				event: unknown,
				ctx: never,
			) => Promise<{ messages: PiMessage[] }>;
			const first: PiMessage =
				form === "control"
					? userMessage([{ type: "text", text: "old screenshot" }, shot()], 1)
					: ({
							...userMessage(
								[
									{
										type: "text",
										text:
											form === "image"
												? "old screenshot "
												: form === "atoms"
													? "old  screenshot "
													: "old screenshot issue://9",
									},
									shot(),
								],
								1,
							),
							richText:
								form === "image"
									? ["old screenshot ", imageAtom]
									: form === "atoms"
										? ["old ", imageAtom, " screenshot ", imageAtom2]
										: ["old screenshot ", mention],
						} as PiMessage);
			const build = () => [
				first,
				assistantToolCall("shot", "screenshot", {}, 2),
				{ ...toolResultMessage("shot", "", 3), content: [shot()] } as PiMessage,
				assistantMessage("answered images", 4),
				...Array.from({ length: 3 }, (_, i) => [
					assistantToolCall(
						`later-${i}`,
						"screenshot",
						{ page: i },
						10 + i * 2,
					),
					toolResultMessage(`later-${i}`, payload, 11 + i * 2),
				]).flat(),
				userMessage([{ type: "text", text: "latest" }], 20),
			];
			const pass = async () => {
				const messages = structuredClone(build());
				const result = await handler({ messages }, {
					...fakeContext(
						sessionId,
						process.cwd(),
						messages.map((_, i) => `entry-${i}`),
						messages,
					),
					model: {
						provider: "opencode-zen",
						id: "gpt-5",
						api: "openai-responses",
						contextWindow: 100_000,
					},
				} as never);
				return result.messages;
			};
			try {
				await pass();
				updateSessionMeta(db, sessionId, {
					lastResponseTime: Date.now(),
					cacheTtl: "59m",
					lastContextPercentage: 1,
					lastInputTokens: 1_000,
				});
				const watermark = Math.max(
					...getTagsBySession(db, sessionId)
						.filter((tag) => tag.messageId.startsWith("entry-3"))
						.map((tag) => tag.tagNumber),
				);
				updateTagStatus(db, sessionId, watermark, "dropped");
				signalPiPendingMaterialization(sessionId);
				const out = await pass();
				const message = out.find((entry) => entry.timestamp === 1) as Message;
				expect(JSON.stringify(message.content)).not.toContain("a".repeat(240));
				expect(texts(message).at(-1)).toBe("[image stripped]");
				if (form === "image")
					expect(message.richText).toEqual([
						expect.stringMatching(/^§\d+§ $/),
						"old screenshot ",
						imageAtom,
						"\n[image stripped]",
					]);
				else if (form === "atoms") {
					expectKeptBetweenAtoms(message, first as Message);
					expect((message.richText as unknown[]).at(-1)).toBe(
						"\n[image stripped]",
					);
				} else expect("richText" in message).toBe(false);
			} finally {
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});
});

// A drop replaces a user message's text with its placeholder and keeps its
// image parts (user images have no tag of their own and are not dropped with
// the text; see createPiUserArrayPart in transcript-pi.ts). A message that
// carries rich text must come out exactly like the same message without it,
// every content part compared, not only the text.
describe("a dropped user message with an image", () => {
	const withImage = (
		form: "control" | "plain" | "atom",
		time: number,
	): Message => {
		const base = {
			role: "user",
			content: [{ type: "text", text: `LOOK${time} at  please` }, png],
			timestamp: time,
		};
		if (form === "control") return base;
		return {
			...base,
			richText:
				form === "plain"
					? [`LOOK${time} at  please`]
					: [`LOOK${time} at `, imageAtom, " please"],
		};
	};
	const strip = (messages: Message[]) =>
		messages.map(({ richText: _richText, ...rest }) => rest);
	const dropFirst = async (
		session: string,
		messages: Message[],
		omp: boolean,
	) => {
		const f = fixture(session, messages, codex, {}, omp);
		await f.pass();
		for (const tag of getTagsBySession(f.db, session).filter((row) =>
			row.messageId.startsWith("entry-1:"),
		))
			queuePendingOp(f.db, session, tag.tagNumber, "drop");
		await f.flush();
		return f.pass(90);
	};
	for (const [host, omp] of [
		["Pi", false],
		["Oh My Pi", true],
	] as const)
		test(`${host}: a message without rich text keeps its image after the drop`, async () => {
			const out = await dropFirst(
				`drop-image-${omp}`,
				[withImage("control", 1), reply(2), userOf("control", "LATEST", 3)],
				omp,
			);
			const first = at(out, 1);
			expect(first.content).toEqual([
				{ type: "text", text: expect.stringMatching(/^\[dropped §\d+§\]$/) },
				png,
			]);
		});
	for (const form of ["plain", "atom"] as const)
		test(`Oh My Pi: a dropped ${form} rich message equals the same message without rich text, every part`, async () => {
			const messages = [
				withImage(form, 1),
				reply(2),
				userOf("control", "LATEST", 3),
			];
			const rich = await dropFirst(`drop-image-${form}`, messages, true);
			const control = await dropFirst(
				`drop-image-${form}-control`,
				strip(messages),
				true,
			);
			const first = at(rich, 1);
			expect("richText" in first).toBe(false);
			expect(first.content).toEqual(at(control, 1).content);
			expect(first.content).toEqual([
				{ type: "text", text: expect.stringMatching(/^\[dropped §\d+§\]$/) },
				png,
			]);
		});
});

test("the settle-step value check above ran on rich rows of these passes", () => {
	expect(settledRows).toBeGreaterThan(20);
});
