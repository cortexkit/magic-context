import { afterAll, afterEach, expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { createRequire } from "node:module";
import { join } from "node:path";
import { queuePendingOp } from "@magic-context/core/features/magic-context/storage";
import { copySessionStateForClone } from "@magic-context/core/features/magic-context/storage-clone";
import {
	readReplayEnvelope,
	updateReplayDocument,
} from "@magic-context/core/features/magic-context/storage-replay-document";
import { createTestTempDir } from "@magic-context/core/shared/test-temp-dir";
import { observePiComparison } from "./__tests__/dispatch-comparison-probe";
import {
	fixture,
	type Message,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import {
	customHosts,
	restoreOmpCustomHostEnvironment,
} from "./__tests__/omp-custom-host";
import {
	responsesModel,
	signedHistory,
} from "./__tests__/responses-signed-history";
import { getPiChannel1Baseline } from "./ctx-reduce-nudge-pi";
import { userMessage } from "./test-utils.test";

const require = createRequire(import.meta.url);
const path = require.resolve("omp-pi-ai-1988/package.json").slice(0, -12);
const { buildResponsesInput } = await import(
	`${path}src/providers/openai-shared.ts`
);
const host = customHosts[2];
const codex = {
	...responsesModel,
	api: "openai-codex-responses",
	provider: "openai-codex",
};
type Fixture = ReturnType<typeof fixture>;
type Row = {
	id?: string;
	type: string;
	role?: string;
	content?: { type: string; text?: string }[];
};
const user = (text: string, time: number) =>
	userMessage(text, time) as unknown as Message;
const items = (message: Message) =>
	(message.providerPayload as { items: Row[] } | undefined)?.items ?? [];
const nativeBytes = (messages: Message[]) =>
	JSON.stringify(messages.flatMap(items));
const wireText = (input: Row[]) =>
	input
		.filter((row) => row.role === "assistant")
		.map((row) => row.content?.map((part) => part.text ?? "").join(""));
const search = {
	type: "web_search_call",
	id: "ws_synthetic",
	status: "completed",
	action: { type: "search", query: "synthetic" },
};

function encode(messages: Message[]): Row[] {
	return buildResponsesInput({
		model: responsesModel,
		context: {
			systemPrompt: ["complete synthetic system"],
			messages: host.convert(messages, responsesModel),
		},
		strictResponsesPairing: false,
		supportsImageDetailOriginal: false,
		nativeHistory: { replay: true, filterReasoning: false },
		includeThinkingSignatures: true,
		repairOrphanOutputs: true,
	});
}

async function dispatch(f: Fixture, input: Row[], extra = {}) {
	const checked = observePiComparison(() =>
		f.emit("before_provider_request", { payload: { input, ...extra } }),
	);
	const result = await checked.result;
	try {
		JSON.stringify(result);
		return { refused: false, difference: checked.difference };
	} catch {
		return { refused: true, difference: checked.difference };
	}
}

function reply(text: string, time: number, model = responsesModel) {
	const a = signedHistory(text, `msg_reply_${time}`);
	return {
		...a,
		timestamp: time,
		api: model.api,
		provider: model.provider,
		model: model.id,
		providerPayload: { ...a.providerPayload, provider: model.provider },
	};
}

function history(older: string, newer: string) {
	return [
		user("first prompt", 1),
		reply(older, 2),
		user("second prompt", 3),
		reply(newer, 4),
		user("third prompt", 5),
	];
}

afterEach(runCleanups);
afterAll(restoreOmpCustomHostEnvironment);

test("the older reply is labelled before, during and after a refused rebuild", async () => {
	const f = fixture(
		"labels-refused",
		history("old answer", "newer answer"),
		responsesModel,
		{},
		true,
	);
	const expected = ["§2§ old answer", "§4§ newer answer"];
	await f.pass();
	const prior = encode(await f.pass());
	expect(f.permitted()).toBe(false);
	expect(wireText(prior)).toEqual(expected);
	expect(await dispatch(f, prior)).toMatchObject({
		refused: false,
		difference: undefined,
	});
	await f.emit("agent_start", {});
	await f.flush();
	const rebuild = encode(await f.pass());
	expect(f.permitted()).toBe(true);
	expect(wireText(rebuild)).toEqual(expected);
	expect(
		(await dispatch(f, rebuild, { previous_response_id: "foreign-response" }))
			.refused,
	).toBe(true);
	await f.emit("agent_start", {});
	const retry = encode(await f.pass());
	expect(f.permitted()).toBe(false);
	expect(wireText(retry)).toEqual(expected);
});

test("the older reply is labelled before, during and after an LKG write fails", async () => {
	const id = "labels-write-failure";
	const f = fixture(
		id,
		history("old answer", "newer answer"),
		responsesModel,
		{},
		true,
	);
	const expected = ["§2§ old answer", "§4§ newer answer"];
	await f.pass();
	expect(wireText(encode(await f.pass()))).toEqual(expected);
	const capture = () =>
		f.db
			.prepare("SELECT capture_sequence FROM lkg_slots WHERE session_id = ?")
			.get(id);
	const prior = capture();
	expect(prior).toBeDefined();
	f.db.exec(`CREATE TRIGGER reject_lkg_insert BEFORE INSERT ON lkg_slots
		WHEN NEW.session_id = '${id}' BEGIN SELECT RAISE(ABORT, 'fixture LKG write failed'); END`);
	await f.flush();
	const candidate = encode(await f.pass());
	expect(f.permitted()).toBe(true);
	const failed = capture();
	if (failed != null) expect(failed).toEqual(prior);
	expect(wireText(candidate)).toEqual(expected);
	expect(await dispatch(f, candidate)).toMatchObject({
		refused: false,
		difference: undefined,
	});
	f.db.exec("DROP TRIGGER reject_lkg_insert");
	await f.emit("agent_start", {});
	f.restart();
	const retry = encode(await f.pass());
	expect(f.permitted()).toBe(false);
	expect(wireText(retry)).toEqual(expected);
});

test("an obsolete strip cannot make a copied number return beside a hosted item", async () => {
	const id = "labels-legacy";
	const a = reply("§42§ Prior search answer", 2, codex);
	a.content = [
		{ type: "text", text: "Prior search answer" },
	] as typeof a.content;
	items(a).unshift(search);
	const f = fixture(
		id,
		[user("first", 1), a, user("next", 3)],
		codex,
		{},
		true,
	);
	await f.pass();
	const nativeReply = a.providerPayload.items[1];
	const key = createHash("sha256")
		.update(
			JSON.stringify([
				nativeReply.id,
				nativeReply.phase,
				nativeReply.content[0].text,
			]),
		)
		.digest("hex");
	const oldState = { piResponsesTagStrips: [key] };
	updateReplayDocument(f.db, id, (doc) => {
		Object.assign(doc, oldState);
		return true;
	});
	for (let i = 0; i < 2; i++) {
		const wire = (await host.send(await f.pass(), codex)).input as Row[];
		expect(f.permitted()).toBe(false);
		expect(wireText(wire)).toEqual(["§2§ Prior search answer"]);
		expect(readReplayEnvelope(f.db, id)).toMatchObject(oldState);
	}
});

test("plain Pi keeps the stored items of a chat from Oh My Pi", async () => {
	const messages = history("§42§ old answer", "newer answer");
	const f = fixture("labels-plain-pi", messages, responsesModel);
	const before = nativeBytes(messages);
	expect(nativeBytes(await f.pass())).toBe(before);
});

test("the reminder's measurement knows a labelled reply by its session entry", async () => {
	const id = "labels-measured";
	const f = fixture(
		id,
		history("§42§ old answer", "newer answer"),
		responsesModel,
		{},
		true,
	);
	await f.pass();
	const keys = getPiChannel1Baseline(id)?.baselineParts.map(
		(part) => part.key.split("\0")[0],
	);
	expect(keys?.slice(-4)).toEqual(["entry-1", "entry-2", "entry-3", "entry-4"]);
});

test("the warm wire replaces a copied number split across native parts", async () => {
	const a = reply("§42§ first half second half", 2);
	const parts = a.providerPayload.items[0].content;
	parts[0].text = "§42";
	parts.push({ ...parts[0], text: "§ first half second half" });
	a.content = [
		{ type: "text", text: "first half second half" },
	] as typeof a.content;
	const f = fixture(
		"labels-split",
		[user("first", 1), a, user("next", 3)],
		responsesModel,
		{},
		true,
	);
	const input = encode(await f.pass());
	expect(wireText(input)).toEqual(["§2§ first half second half"]);
	expect(await dispatch(f, input)).toMatchObject({
		refused: false,
		difference: undefined,
	});
});

test("a signed response gets its number beside a hosted web search", async () => {
	const a = reply("Synthetic search answer.", 2, codex);
	items(a).unshift(search);
	const f = fixture(
		"labels-hosted",
		[user("first", 1), a, user("next", 3)],
		codex,
		{},
		true,
	);
	const wire = (await host.send(await f.pass(), codex)).input as Row[];
	expect(wire.some((row) => row.type === "web_search_call")).toBe(true);
	expect(wireText(wire)).toEqual(["§2§ Synthetic search answer."]);
});

test("a wrong ordinal is reported but sent; a labelled resend of dropped text is refused", async () => {
	const session = "labels-dropped";
	const chat = history("old answer", "newer answer");
	const older = chat[1] as ReturnType<typeof reply>;
	const sibling = signedHistory("kept sibling", "msg_sibling");
	older.content.push(...sibling.content);
	older.providerPayload.items.push(...sibling.providerPayload.items);
	const f = fixture(session, chat, responsesModel, {}, true);
	const labelled = encode(await f.pass());
	const wrong = structuredClone(labelled);
	const answer = wrong.find((row) => row.role === "assistant");
	if (!answer?.content?.[0]) throw new Error("Missing labelled reply");
	answer.content[0].text = "§3§ old answer";
	const mismatch = await dispatch(f, wrong);
	expect(mismatch.refused).toBe(false);
	expect(mismatch.difference).toBeDefined();
	await f.emit("agent_start", {});
	queuePendingOp(f.db, session, 2, "drop", 1);
	await f.flush();
	const dropped = encode(await f.pass());
	expect(wireText(dropped)).toEqual([
		"[dropped §2§]",
		"§3§ kept sibling",
		"§5§ newer answer",
	]);
	expect(await dispatch(f, dropped)).toMatchObject({
		refused: false,
		difference: undefined,
	});
	const stale = structuredClone(dropped);
	const staleAnswer = stale.find((row) => row.role === "assistant");
	if (!staleAnswer?.content?.[0]) throw new Error("Missing dropped reply");
	staleAnswer.content[0].text = "§2§ old answer";
	expect((await dispatch(f, stale)).refused).toBe(true);
});

const sideTail: Message[] = [
	{
		role: "developer",
		attribution: "agent",
		timestamp: 6,
		content:
			"<system-reminder>\nEphemeral side-channel turn; reuses current conversation context.\nTool catalog attached only to keep prompt cache warm; tools NOT available this turn.\nDo NOT emit tool calls; reply plain text only. Tool calls discarded without execution.\n</system-reminder>",
	},
	{ ...user("a side question", 7), attribution: "agent" },
];

test("100 generated histories keep the same native bytes across pass and session boundaries", async () => {
	const { dir, cleanup } = createTestTempDir("mc-native-labels-");
	try {
		for (let seed = 0; seed < 100; seed++) {
			const session = `native-labels-${seed}`;
			const dbPath = join(dir, `${seed}.db`);
			const text =
				seed % 3 === 0
					? `Prior reply ${seed}.`
					: `Prior reply ${seed}, with §71§ inside.`;
			const chat = history(
				seed % 2 === 0 ? `§42§ ${text}` : text,
				`Next reply ${seed}.`,
			);
			const [a, b] = [chat[1], chat[3]] as [
				ReturnType<typeof reply>,
				ReturnType<typeof reply>,
			];
			a.content[0].text = text;
			if (seed % 3 === 0) {
				Reflect.deleteProperty(a.content[0], "textSignature");
				const [first] = a.providerPayload.items[0].content;
				first.text = seed % 2 === 0 ? "§42" : text.slice(0, 3);
				a.providerPayload.items[0].content.push({
					...first,
					text: seed % 2 === 0 ? `§ ${text}` : text.slice(3),
				});
			}
			if (seed % 4 === 0) items(a).unshift(search);
			if (seed % 5 === 0) {
				const sibling = signedHistory(`Sibling ${seed}.`, "msg_sibling");
				b.content.push(...sibling.content);
				b.providerPayload.items.push(...sibling.providerPayload.items);
			}
			if (seed % 7 === 0)
				items(b).unshift({
					type: "reasoning",
					id: "rs_synthetic",
					encrypted_content: `opaque-${seed}`,
					summary: [],
				} as Row);
			const f = fixture(session, chat, responsesModel, {}, true, dbPath);
			const first = await f.pass();
			const expected = nativeBytes(first);
			const expectedText = [`§2§ ${text}`, `§4§ Next reply ${seed}.`];
			if (seed % 5 === 0) expectedText.push(`§5§ Sibling ${seed}.`);
			expect(wireText(first.flatMap(items))).toEqual(expectedText);
			const same = (messages: Message[]) =>
				expect({ seed, bytes: nativeBytes(messages) }).toEqual({
					seed,
					bytes: expected,
				});
			same(await f.pass());
			switch (seed % 5) {
				case 0: {
					same(await f.pass(0, [...chat, ...sideTail]));
					break;
				}
				case 1: {
					f.restart();
					same(await f.pass());
					break;
				}
				case 2: {
					const second = fixture(
						session,
						chat,
						responsesModel,
						{},
						true,
						dbPath,
					);
					same(await second.pass());
					break;
				}
				case 3: {
					const cloneId = `${session}-clone`;
					const copied = copySessionStateForClone(f.db, session, cloneId, {
						includeMessageId: () => true,
						includeTag: () => true,
						resolveBoundaryOrdinal: () => undefined,
						selectPendingPiMarker: () => null,
					});
					expect(copied.tagsCopied).toBeGreaterThan(0);
					const cloned = fixture(
						cloneId,
						chat,
						responsesModel,
						{},
						true,
						dbPath,
					);
					same(await cloned.pass());
					break;
				}
				case 4: {
					await f.flush();
					const rebuilding = await f.pass();
					same(rebuilding);
					expect(
						(
							await dispatch(f, encode(rebuilding), {
								previous_response_id: "foreign-response",
							})
						).refused,
					).toBe(true);
					await f.emit("agent_start", {});
					same(await f.pass());
					break;
				}
			}
			runCleanups();
		}
	} finally {
		runCleanups();
		cleanup();
	}
}, 120_000);
