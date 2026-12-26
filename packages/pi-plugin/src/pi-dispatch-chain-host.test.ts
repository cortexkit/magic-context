import { afterAll, afterEach, describe, expect, test } from "bun:test";
import {
	CHAIN_CWD,
	type ChainTurn,
	chainGuard,
	chainReply,
	chainTurn,
} from "./__tests__/omp-chain-host";
import {
	customHosts,
	restoreOmpCustomHostEnvironment,
} from "./__tests__/omp-custom-host";
import {
	CHAIN_TAILS,
	FOLD_AUDIO,
	FOLD_IMAGE,
	FOLD_ROWS,
	FOLD_VIDEO,
	type FoldMessage,
	foldAttached,
	foldCustom,
	foldModel,
	foldResult,
	foldText,
	foldUser,
	holdsMedia,
	stampFolds,
} from "./__tests__/omp-fold-shapes";
import { preparePiNativeResponseTags } from "./native-replay-tags-pi";
import { __setPiHarnessKindForTesting } from "./pi-harness-kind";
import { createTestDb } from "./test-utils.test";

// A turn that Oh My Pi continues from the stored response sends only what
// follows it. The host's own code builds each request here and decides that it
// can be continued, and the plugin's registered hooks judge it.

afterEach(() => __setPiHarnessKindForTesting(undefined));
afterAll(restoreOmpCustomHostEnvironment);

const host = customHosts[2];
const APIS = ["openai-codex-responses", "openai-responses"] as const;
const MIDNIGHT = ["2026-01-01", "2026-01-02"] as const;
const separate = { foldUserAfterToolResult: false };
const models = {
	"text and images": [["text", "image"], separate],
	"text, images and audio": [["text", "image", "audio"], separate],
	"text only": [["text"], separate],
	"text and audio": [["text", "audio"], separate],
	"Gemini 4": [["text", "image", "audio"], {}],
	"Gemini 4 with outputs in JSON": [
		["text", "image"],
		{ wrapToolResultJson: true },
	],
	"a model that reads videos": [
		["text", "image"],
		{ ...separate, supportsVideoRead: true },
	],
} as const;

const RESULT = (
	content: unknown[] = [foldText("file body")],
	isError = false,
) => foldResult("call_1|fc_call_1", content, { isError });
/** Every tail as the turn that carries it. */
const turns = (names?: RegExp): [string, ChainTurn][] =>
	[
		...Object.entries(CHAIN_TAILS).map(
			([name, { result, failed, rows }]): [string, ChainTurn] => [
				name,
				{
					calls: result ? 1 : 0,
					prepared: [...(result ? [RESULT(result, failed)] : []), ...rows],
				},
			],
		),
		...Object.entries(FOLD_ROWS).flatMap(
			([name, row]): [string, ChainTurn][] => [
				[name, { prepared: [row, foldUser([foldText("and then this")])] }],
				[`${name} behind a result`, { calls: 1, prepared: [RESULT(), row] }],
			],
		),
	].filter(([name]) => !names || names.test(name)) as [string, ChainTurn][];

// These have no plan for a continued request, so their turn is still stopped.
const UNPLANNED = /^(notice with image|rich skill|compaction)/;
// A prompt without any text gets a row of its own once a reminder is in it.
const EMPTY = /^(blank|empty list|excluded)/;

for (const api of APIS)
	describe(`a continued request on ${api}`, () => {
		for (const [label, [input, compat]] of Object.entries(models)) {
			if ("supportsVideoRead" in compat && api !== "openai-responses") continue;
			for (const dates of [undefined, MIDNIGHT])
				test(`${label}: every tail the host sends is accepted${dates ? " when the date changed" : ""}`, async () => {
					const model = foldModel(api, { input }, compat);
					const refused: string[] = [];
					let continued = 0;
					for (const [name, turn] of turns()) {
						if (UNPLANNED.test(name) || (dates && EMPTY.test(name))) continue;
						// The host describes an image in words for such a model on Codex, and
						// sends the whole request; see the test of the version wiring.
						const result = await chainTurn(host, model, { ...turn, dates });
						if (result.continued) continued++;
						if (result.refusal) refused.push(`${name}: ${result.refusal}`);
						if (dates)
							expect(JSON.stringify(result.input)).toContain(MIDNIGHT[1]);
					}
					expect(refused).toEqual([]);
					expect(continued).toBeGreaterThan(90);
				}, 60_000);
		}

		test("the exact comparison notices any different row, text, role or attachment in a tail", async () => {
			const accepted: string[] = [];
			let refused = 0;
			for (const [input, compat] of [
				models["text, images and audio"],
				models["Gemini 4"],
				...(api === "openai-responses"
					? [models["a model that reads videos"]]
					: []),
			]) {
				const model = foldModel(api, { input }, compat);
				for (const [name, turn] of turns(
					/audio|video|mentioned|shell|run|summary|developer|todo/,
				)) {
					let sent: Body[] = [];
					await chainTurn(host, model, {
						...turn,
						change: (items) => (sent = structuredClone(items)),
					});
					for (const [change, items] of changes(sent)) {
						const { difference } = await chainTurn(host, model, {
							...turn,
							change: () => items,
						});
						if (difference) refused++;
						else accepted.push(`${name}: ${change}`);
					}
				}
			}
			expect(accepted).toEqual([]);
			expect(refused).toBeGreaterThan(500);
		}, 120_000);

		test("the exact comparison notices a reminder of another date form, folder or place", async () => {
			const prompt = foldUser([foldText("go on")]);
			for (const compat of [separate, {}])
				for (const [prepared, calls] of [
					[[prompt], 0],
					[[foldUser([foldText("one")]), prompt], 0],
					[[RESULT()], 1],
					[[RESULT(), prompt], 1],
					[[RESULT(), FOLD_ROWS["developer text"]], 1],
				] as [FoldMessage[], number][]) {
					const model = foldModel(api, {}, compat);
					const turn = { prepared, calls, dates: MIDNIGHT };
					const { input, refusal } = await chainTurn(host, model, turn);
					expect(refusal).toBeUndefined();
					const text = JSON.stringify(input);
					const wrong = [
						text.replace(MIDNIGHT[1], "2026-02-30"),
						text.replace(MIDNIGHT[1], "tomorrow"),
						text.replace(`'${CHAIN_CWD}'`, "'/elsewhere'"),
						text.replace("Do not repeat", "Repeat"),
						text.replace("Today: ", "Today:  "),
					];
					for (const body of wrong) {
						expect(body).not.toBe(text);
						expect(
							(
								await chainTurn(host, model, {
									...turn,
									change: () => JSON.parse(body),
								})
							).difference,
						).toContain("delta differs");
					}
					// The host puts one reminder in one place.
					const reminder = {
						role: api === "openai-responses" ? "user" : "developer",
						content: [{ type: "input_text", text: REMINDER }],
					};
					const { input: plain } = await chainTurn(host, model, {
						prepared,
						calls,
					});
					for (const items of [
						[reminder, ...plain],
						[...input, reminder],
						[reminder, ...input],
						...(prepared.at(-1) === prompt ? [[...plain, reminder]] : []),
					])
						expect(
							(await chainTurn(host, model, { ...turn, change: () => items }))
								.difference,
						).toBeDefined();
				}
		}, 60_000);

		test("the exact comparison notices a reminder naming another folder", async () => {
			const { difference } = await chainTurn(host, foldModel(api), {
				prepared: [foldUser([foldText("go on")])],
				cwd: "/elsewhere",
			});
			expect(difference).toContain("delta differs");
		});
	});

// biome-ignore lint/suspicious/noExplicitAny: foreign wire shape
type Body = any;
const REMINDER = `<system-reminder>\nToday: ${MIDNIGHT[1]}; current working directory: '${CHAIN_CWD}'. Do not repeat this information in your reply.\n</system-reminder>`;

/** The items with one thing changed, for every item and every text in them. */
function* changes(items: Body[]): Generator<[string, Body[]]> {
	for (const [index, item] of items.entries()) {
		yield [`item ${index} missing`, items.filter((_, at) => at !== index)];
		yield [`item ${index} twice`, items.toSpliced(index, 0, item)];
		if (index)
			yield [
				`item ${index} moved`,
				items.toSpliced(index, 1).toSpliced(index - 1, 0, item),
			];
		if (item.role)
			yield [
				`item ${index} in another role`,
				items.with(index, {
					...item,
					role: item.role === "user" ? "developer" : "user",
				}),
			];
		const parts = item.content ?? item.output;
		if (Array.isArray(parts))
			for (const [at] of parts.entries()) {
				const key = item.content ? "content" : "output";
				yield [
					`part ${at} of item ${index} missing`,
					items.with(index, { ...item, [key]: parts.toSpliced(at, 1) }),
				];
				for (const field of ["text", "image_url", "audio_url", "video_id"])
					if (typeof parts[at][field] === "string")
						yield [
							`${field} of part ${at} of item ${index} changed`,
							items.with(index, {
								...item,
								[key]: parts.with(at, {
									...parts[at],
									[field]: `${parts[at][field]}.`,
								}),
							}),
						];
			}
		else
			yield [
				`text of item ${index} changed`,
				items.with(index, {
					...item,
					[item.content ? "content" : "output"]: `${parts}.`,
				}),
			];
	}
}

test("shell commands and summaries read as each host version writes them", async () => {
	for (const old of customHosts.slice(0, 2)) {
		const refused: string[] = [];
		for (const [name, turn] of turns(/shell|run|summary|mentioned|todo/)) {
			if (holdsMedia(name)) continue;
			const { continued, refusal } = await chainTurn(
				old,
				foldModel("openai-codex-responses"),
				turn,
			);
			if (!name.startsWith("excluded shell command behind"))
				expect(continued).toBe(true);
			if (refusal) refused.push(`${name}: ${refusal}`);
		}
		expect(refused).toEqual([]);
	}
});

test("the exact comparison models the date reminder on Codex and plain Responses, but not on Azure", async () => {
	// Azure never continues a stored response; a request that claims to is judged
	// all the same.
	const prepared = [foldUser([foldText("go on")])];
	for (const [api, accepted] of [
		["openai-codex-responses", true],
		["openai-responses", true],
		["azure-openai-responses", false],
	] as const) {
		const { difference, refusal } = await chainTurn(host, foldModel(api), {
			prepared,
			dates: MIDNIGHT,
		});
		expect(difference === undefined).toBe(accepted);
		expect(refusal).toBeUndefined();
		expect(
			(await chainTurn(host, foldModel(api), { prepared })).refusal,
		).toBeUndefined();
	}
});

test("a text-only Codex model gets the whole request for an image of any message", async () => {
	// From 19.2.0 the host describes such an image in words the plugin cannot
	// know, so it asks for the full request instead of the continuation.
	const model = foldModel("openai-codex-responses", { input: ["text"] });
	for (const [name, turn] of turns(
		/^(mentioned image|shell command with image|typed text) /,
	)) {
		const { frame, input } = await chainTurn(host, model, turn);
		if (name.startsWith("typed text")) expect(frame).toBeUndefined();
		else expect(frame).toMatchObject({ input });
		expect((frame as Body | undefined)?.previous_response_id).toBeUndefined();
	}
});

test("Codex sends a whole frame for a newly labelled reply and continues from its next tool response", async () => {
	const model = foldModel("openai-codex-responses");
	const guard = chainGuard(host.version, model);
	const injector = host.reminders();
	const request = (messages: FoldMessage[]) =>
		host.encode(
			injector.transform(
				{ systemPrompt: ["system"], messages: host.convert(messages, model) },
				"2026-01-01",
				CHAIN_CWD,
			).messages,
			model,
		);
	const itemsOf = (message: FoldMessage) =>
		(message.providerPayload as { items: unknown[] }).items;
	const first = stampFolds([
		foldUser([foldText("<session-history>managed</session-history>")]),
		foldUser([foldText("first prompt")]),
	]);
	const answer = { ...chainReply(model, 0), timestamp: 3 };
	await guard.pass(first);
	const firstFrame = await request(first);
	expect(guard.send(firstFrame).refusal).toBeUndefined();
	guard.respond(answer);

	const db = createTestDb();
	let labelled: FoldMessage;
	try {
		const content = (answer.content as { text: string }[]).map((part) => ({
			...part,
			text: "§2§ done",
		}));
		const result = preparePiNativeResponseTags({
			db,
			sessionId: "codex-label-chain",
			messages: [{ ...answer, content }],
			tagging: true,
			mayRebuild: true,
		});
		const replacement = result.replacements.get(0);
		if (!replacement) throw new Error("Expected a native label edit");
		labelled = replacement;
	} finally {
		db.close();
	}
	const second = stampFolds([
		...first,
		labelled,
		foldUser([foldText("read it")]),
	]);
	await guard.pass(second);
	const secondFrame = await request(second);
	expect(host.delta(firstFrame, itemsOf(answer), secondFrame)).toBeNull();
	expect(JSON.stringify(secondFrame.input)).toContain("§2§ done");
	const whole = guard.send(secondFrame);
	expect(whole.difference).toBeUndefined();
	expect(whole.refusal).toBeUndefined();

	// This response has only a tool call, so there is no new text to label on the next turn.
	const call = { ...chainReply(model, 1), timestamp: 5, responseId: "resp_2" };
	guard.respond(call);
	const third = stampFolds([...second, call, RESULT()]);
	await guard.pass(third);
	const thirdFrame = await request(third);
	const delta = host.delta(secondFrame, itemsOf(call), thirdFrame);
	expect(delta).not.toBeNull();
	const continued = guard.send({
		...thirdFrame,
		input: delta,
		previous_response_id: "resp_2",
	});
	expect(continued.difference).toBeUndefined();
	expect(continued.refusal).toBeUndefined();
});

test("a hidden notice of the user's attachment is a developer row, a prompt kind is not", async () => {
	const model = foldModel("openai-codex-responses");
	const notice = foldCustom("audio-attachment", "at /fixture/talk.mp3", {
		attribution: "user",
		display: false,
	});
	const { input, refusal } = await chainTurn(host, model, {
		prepared: [notice, foldUser([FOLD_AUDIO, FOLD_IMAGE])],
	});
	expect(refusal).toBeUndefined();
	expect(input.map((item) => item.role)).toEqual(["developer", "user"]);
});

test("media of several tool results stands in one message behind the last", async () => {
	for (const api of APIS)
		for (const [compat, media] of [
			[separate, [FOLD_AUDIO]],
			// An image stays inside the output it came with; only audio moves.
			[separate, [FOLD_IMAGE, FOLD_AUDIO]],
			...(api === "openai-responses"
				? [[{ ...separate, supportsVideoRead: true }, [FOLD_VIDEO]] as const]
				: []),
		] as const)
			for (const second of [[], [{ ...FOLD_AUDIO, data: "T1RIRVI=" }]]) {
				const model = foldModel(
					api,
					{ input: ["text", "image", "audio"] },
					compat,
				);
				const turn = {
					calls: 2,
					prepared: [
						foldResult("call_1|fc_call_1", [foldText("one"), ...media]),
						foldResult("call_2|fc_call_2", [foldText("two"), ...second]),
					],
				};
				const { continued, input, refusal } = await chainTurn(
					host,
					model,
					turn,
				);
				expect(continued).toBe(true);
				expect(input.map((item) => item.type ?? item.role)).toEqual([
					"function_call_output",
					"function_call_output",
					"user",
				]);
				expect(input[2].content).toHaveLength(second.length ? 4 : 2);
				expect(refusal).toBeUndefined();
				// The first result's media right behind it instead.
				const apart = [
					input[0],
					{ ...input[2], content: input[2].content.slice(0, 2) },
					input[1],
					...(second.length
						? [{ ...input[2], content: input[2].content.slice(2) }]
						: []),
				];
				expect(
					(await chainTurn(host, model, { ...turn, change: () => apart }))
						.difference,
				).toContain("delta differs");
			}
});

describe("the notices that name an attached video", () => {
	const model = foldModel(
		"openai-responses",
		{},
		{ ...separate, supportsVideoRead: true },
	);
	const notice = (ref: number) =>
		foldAttached("video", { index: 1, ref, path: `/fixture/${ref}.mp4` });
	const prompt = foldUser([foldText("see this"), FOLD_VIDEO.preview]);
	/** The media the host sends for the prompt, and the verdict on it. */
	const media = async (...rows: FoldMessage[]) => {
		const { input, refusal } = await chainTurn(host, model, {
			prepared: [...rows, prompt],
		});
		expect(refusal).toBeUndefined();
		return input
			.at(-1)
			.content.slice(1)
			.map((part: Body) => part.video_id ?? part.type);
	};

	test("count up to a visible message in front of the prompt", async () => {
		const visible = foldCustom("notice", "a job has ended");
		expect(await media(notice(5))).toEqual(["vid_5"]);
		expect(await media(visible, notice(5))).toEqual(["vid_5"]);
		expect(await media({ ...visible, display: false }, notice(5))).toEqual([
			"vid_5",
		]);
		expect(await media(notice(5), { ...visible, display: false })).toEqual([
			"vid_5",
		]);
		expect(await media(notice(5), visible)).toEqual(["input_image"]);
	});

	test("the one farthest from the prompt names a video two of them claim", async () => {
		expect(await media(notice(5), notice(6))).toEqual(["vid_5"]);
		expect(await media(notice(6), notice(5))).toEqual(["vid_6"]);
	});
});

test("a shell command of whose output nothing is left names no range of lines", async () => {
	for (const old of customHosts) {
		const tools = `${old.agent}src/tools/`;
		const { OutputSink } = await import(
			old.version.startsWith("18.")
				? Bun.resolveSync("@oh-my-pi/pi-tui/tools/streaming-output", old.agent)
				: `${tools}streaming-output.ts`
		);
		const { outputMeta } = await import(`${tools}output-meta.ts`);
		// The host's own summary of an output whose last character alone is larger
		// than what it may keep.
		const sink = new OutputSink({ spillThreshold: 2 });
		sink.push("first\n\u20ac");
		const summary = await sink.dump();
		const meta = outputMeta()
			.truncationFromSummary(summary, { direction: "tail" })
			.get();
		expect(meta.truncation.shownRange).toEqual({ start: 3, end: 2 });
		const { continued, input, refusal } = await chainTurn(
			old,
			foldModel("openai-codex-responses"),
			{
				prepared: [
					{
						role: "bashExecution",
						command: "make",
						output: summary.output,
						exitCode: 0,
						cancelled: false,
						meta,
					},
				],
			},
		);
		expect(continued).toBe(true);
		expect(input[0].content[0].text).toContain("[Showing 0 of 2 lines");
		expect(refusal).toBeUndefined();
	}
});
