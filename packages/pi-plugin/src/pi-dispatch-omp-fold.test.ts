import { afterAll, describe, expect, test } from "bun:test";
import {
	customHosts,
	restoreOmpCustomHostEnvironment,
} from "./__tests__/omp-custom-host";
import {
	FOLD_APIS,
	FOLD_AUDIO,
	FOLD_FRONTS,
	FOLD_IMAGE,
	FOLD_ROWS,
	type FoldApi,
	type FoldMessage,
	type FoldModel,
	foldAssistant,
	foldCall,
	foldCustom,
	foldHistories,
	foldModel,
	foldResult,
	foldText,
	foldUser,
	stampFolds,
} from "./__tests__/omp-fold-shapes";
import { piEncodeChainTail } from "./pi-dispatch-chain-tail";
import {
	piOmpFoldedHistory,
	piOmpFoldsUserMessages,
} from "./pi-dispatch-omp-fold";
import { piOmpVoiceRows } from "./pi-dispatch-omp-voice";
import { piChainDeltaMismatch } from "./pi-dispatch-rich-text-row";
import {
	piDispatchRowCount,
	piPreparedDispatchRowLimit,
	piPreparedStructureMismatch,
	preparePiDispatch,
} from "./pi-dispatch-structure";

// For a Gemini 4 model Oh My Pi puts a message that follows a tool result
// inside that result. Its own code builds every request compared here.

afterAll(restoreOmpCustomHostEnvironment);

const host = customHosts[2];
type Body = Awaited<ReturnType<typeof host.send>>;
const plan = (
	messages: FoldMessage[],
	model: FoldModel,
	version: string | undefined = host.version,
) =>
	preparePiDispatch(messages, model as never, true, "/fixture", version)
		.structure;
const difference = (
	body: Body,
	messages: FoldMessage[],
	model: FoldModel,
	version?: string,
) => piPreparedStructureMismatch(body, plan(messages, model, version));
const rowsOf = (body: Body): Body[] => body.messages ?? body.input;
const outputOf = (row: Body): Body => row.content ?? row.output;
/** The request with the output of its last tool result changed. */
const withOutput = (body: Body, change: (output: Body) => unknown): Body => {
	const copy = structuredClone(body);
	const row = rowsOf(copy).findLast(
		(value) => value.role === "tool" || value.type === "function_call_output",
	);
	row[row.content === undefined ? "output" : "content"] = change(outputOf(row));
	return copy;
};
const behindResult = (model: FoldModel, ...rows: FoldMessage[]) =>
	stampFolds([...FOLD_FRONTS["a result"](model), ...rows]);

describe("whether the host folds for a model", () => {
	test("is read from the model as the host's catalogue wrote it", async () => {
		const catalogue = await import(
			Bun.resolveSync("@oh-my-pi/pi-catalog/models", host.agent)
		);
		const answers = { always: 0, never: 0, possible: 0 };
		for (const provider of catalogue.getBundledProviders())
			for (const model of catalogue.getBundledModels(provider)) {
				const answer = piOmpFoldsUserMessages(model, host.version);
				answers[answer]++;
				if (!model.compat) continue;
				expect(answer).toBe(
					model.compat.foldUserAfterToolResult ? "always" : "never",
				);
			}
		expect(answers.always).toBeGreaterThan(30);
		expect(answers.never).toBeGreaterThan(1000);
	});

	test("begins with 19.1.0, and an unreadable version is a current host", () => {
		const model = foldModel("openai-completions");
		expect(piOmpFoldsUserMessages(model, "19.0.1")).toBe("never");
		expect(piOmpFoldsUserMessages(model, "19.1.0")).toBe("always");
		expect(piOmpFoldsUserMessages(model)).toBe("always");
		expect(piOmpFoldsUserMessages(undefined)).toBe("never");
	});

	test("stays open for an extension's own API, whose model has no switch", async () => {
		const { buildModel } = await import(
			Bun.resolveSync("@oh-my-pi/pi-catalog/build", host.agent)
		);
		const model = (api: string, id: string, compat?: FoldMessage) =>
			buildModel({
				...foldModel("openai-completions"),
				identity: undefined,
				api,
				id,
				compat,
			});
		const answer = (...args: Parameters<typeof model>) => {
			const built = model(...args);
			expect(built.compat).toBeUndefined();
			return piOmpFoldsUserMessages(built, host.version);
		};
		expect(answer("extension-api", "google/gemini-4-neon")).toBe("possible");
		expect(answer("extension-api", "google/gemini-3-pro")).toBe("never");
		expect(answer("extension-api", "gpt-5")).toBe("never");
		const off = { foldUserAfterToolResult: false };
		const on = { foldUserAfterToolResult: true };
		expect(answer("extension-api", "google/gemini-4-neon", off)).toBe("never");
		expect(answer("extension-api", "gpt-5", on)).toBe("possible");
		// The host's own converter for this one never folds.
		expect(answer("kiro-api", "google/gemini-4-neon")).toBe("never");
	});
});

for (const api of FOLD_APIS)
	describe(`messages behind a tool result on ${api}`, () => {
		// The host's Chat converter is one of the two OpenRouter can use, and file
		// mentions are not modelled for that API name.
		const planned = (name: string) =>
			api !== "openrouter" || !name.includes("mentioned");
		for (const [label, input, compat] of [
			["with images", ["text", "image"], {}],
			["with images and audio", ["text", "image", "audio"], {}],
			["text only", ["text"], {}],
			["outputs in JSON", ["text", "image"], { wrapToolResultJson: true }],
		] as const)
			test(`every shape is predicted, ${label}`, async () => {
				const model = foldModel(api, { input }, compat);
				const differences: string[] = [];
				let compared = 0;
				for (const [name, messages] of foldHistories(model, host.version)) {
					if (!planned(name)) continue;
					compared++;
					const mismatch = difference(
						await host.send(messages, model),
						messages,
						model,
					);
					if (mismatch) differences.push(`${name}: ${mismatch}`);
				}
				expect(differences).toEqual([]);
				expect(compared).toBeGreaterThan(1500);
			}, 60_000);

		test("a message that is missing, changed, moved or added is refused", async () => {
			const model = foldModel(api);
			const accepted: string[] = [];
			let refused = 0;
			const check = async (
				name: string,
				prepared: FoldMessage[],
				sent: FoldMessage[],
			) => {
				if (
					difference(
						await host.send(stampFolds(sent), model),
						stampFolds(prepared),
						model,
					)
				)
					refused++;
				else accepted.push(name);
			};
			// Rows the host does not send, or whose text is only white space.
			const silent = /blank|empty|excluded|voice end/;
			const changed = (row: FoldMessage): FoldMessage =>
				JSON.parse(
					JSON.stringify(row)
						.replaceAll(/do that|stop|look here/g, "do not")
						.replaceAll(/mind the|a job|from a|the skill's|first part/g, "old")
						.replaceAll(/built|print\(1\)|say it|passed on|the call/g, "other")
						.replaceAll(/a\.(md|png|mp3|mp4)"/g, 'z.$1"')
						.replaceAll(/see "/g, 'sea "'),
				);
			for (const [name, row] of Object.entries(FOLD_ROWS)) {
				if (silent.test(name) || !planned(name)) continue;
				for (const front of ["a result", "an empty result", "three results"]) {
					const before = FOLD_FRONTS[front](model);
					const label = `${name} behind ${front}`;
					await check(`${label}, missing`, [...before, row], before);
					const next = foldUser("and then this");
					await check(
						`${label}, missing in front of another`,
						[...before, row, next],
						[...before, next],
					);
					// An image without a text has no place of its own in the output's
					// text, and an image more is noticed only where another is planned.
					if (name !== "image alone") {
						await check(
							`${label}, moved`,
							[...before, row, next],
							[...before, next, row],
						);
						await check(
							`${label}, added`,
							[...before, next],
							[...before, next, row],
						);
					}
					if (JSON.stringify(changed(row)) !== JSON.stringify(row))
						await check(
							`${label}, changed`,
							[...before, row],
							[...before, changed(row)],
						);
				}
			}
			expect(accepted).toEqual([]);
			expect(refused).toBeGreaterThan(400);
		}, 60_000);
	});

describe("a message typed while the agent works, on Gemini 4", () => {
	const model = foldModel("openai-completions");
	const steered = foldUser([foldText("stop")], { steering: true });
	const kinds: [string, FoldMessage][] = [
		["typed", steered],
		["a notice", foldCustom("notice", "a job has ended")],
		["from another agent", foldCustom("irc:incoming", "from a peer")],
	];
	for (const [name, row] of kinds)
		test(`${name}: is sent inside the result and accepted`, async () => {
			const messages = behindResult(model, row);
			const body = await host.send(messages, model);
			expect(rowsOf(body).map((value) => value.role)).toEqual([
				"system",
				"user",
				"assistant",
				"tool",
			]);
			expect(difference(body, messages, model)).toBeUndefined();
			expect(difference(body, messages, model, undefined)).toBeUndefined();
			// A host without the folding sends one more row.
			expect(difference(body, messages, model, "19.0.1")).toBe(
				"row=3 expectedRows=4 actualRows=3 expectedRole=user actualRole=missing expectedCalls=0 actualCalls=0 expectedResults=0 actualResults=0 comparison=count",
			);
		});

	test("keeps its row on a model without the switch, and on 19.0.1", async () => {
		const other = foldModel(
			"openai-completions",
			{},
			{ foldUserAfterToolResult: false },
		);
		const messages = behindResult(other, steered);
		const body = await host.send(messages, other);
		expect(rowsOf(body)).toHaveLength(5);
		expect(difference(body, messages, other)).toBeUndefined();
		expect(difference(body, messages, model, "19.0.1")).toBeUndefined();
		expect(difference(body, messages, model, "19.1.0")).toContain(
			"comparison=content",
		);
	});

	test("the row count and its limit are those of the folded request", async () => {
		const messages = behindResult(model, steered);
		const prepared = plan(messages, model);
		const body = await host.send(messages, model);
		expect(piDispatchRowCount(body, prepared)).toBe(3);
		expect(piPreparedDispatchRowLimit(prepared)).toBe(3);
	});
});

describe("what the host may change in a folded message", () => {
	const model = foldModel("openai-completions");
	const token = `ghp_${"a1B2".repeat(9)}`;

	test("a secret it hides, at the start of the text too", async () => {
		const messages = behindResult(model, foldUser(`${token} is the key`));
		const body = await host.send(messages, model);
		expect(outputOf(rowsOf(body).at(-1))).toBe(
			`file body\n${token} is the key`,
		);
		expect(difference(body, messages, model)).toBeUndefined();
		for (const [text, accepted] of [
			["file body\n[github_token_redacted] is the key", true],
			["file body\n$$ABCD:L$$ is the key", true],
			["file body\n[github_token_redacted] is a key", false],
			["file body\nREPLACED is the key", false],
		] as const)
			expect(
				difference(
					withOutput(body, () => text),
					messages,
					model,
				) === undefined,
			).toBe(accepted);
	});

	test("the date reminder it writes behind any message", async () => {
		const messages = behindResult(model, foldUser("one"), foldUser("two"));
		const reminder = {
			role: "developer",
			content:
				"<system-reminder>\nToday: 2026-12-23; cwd: /fixture\n</system-reminder>",
		};
		const [prompt, call, result, one, two] = messages;
		const sent = [prompt, call, result, reminder, one, reminder, two, reminder];
		const body = await host.send(stampFolds(sent), model);
		expect(rowsOf(body)).toHaveLength(4);
		expect(difference(body, messages, model)).toBeUndefined();
	});

	test("a tool result changed after the pass, as long as the messages are whole", async () => {
		const messages = behindResult(model, foldUser("then go on with it"));
		const body = await host.send(messages, model);
		const sent = (output: string) =>
			difference(
				withOutput(body, () => output),
				messages,
				model,
			);
		expect(sent("shortened\nthen go on with it")).toBeUndefined();
		expect(sent("shortened\nthen go on")).toContain("comparison=content");
		expect(sent("shortened")).toContain("comparison=content");
	});

	test("a short text the tool's own output ends with does not stand for the message", async () => {
		const front = [
			foldUser("prompt"),
			foldAssistant(model, [foldCall("call_1")]),
			foldResult("call_1", [foldText("all is ok")]),
		];
		const messages = stampFolds([...front, foldUser("ok")]);
		expect(
			difference(await host.send(messages, model), messages, model),
		).toBeUndefined();
		expect(
			difference(await host.send(stampFolds(front), model), messages, model),
		).toContain("comparison=content");
	});

	test("an image dropped for the provider's limit leaves a note", async () => {
		for (const api of ["openai-completions", "openai-responses"] as const) {
			const model = foldModel(api);
			const messages = behindResult(
				model,
				foldUser([foldText("look"), FOLD_IMAGE, foldText("closely")]),
			);
			const sent = (...blocks: FoldMessage[]) =>
				host
					.send(behindResult(model, foldUser(blocks)), model)
					.then((body) => difference(body, messages, model));
			const note = foldText("[1 image omitted: provider image limit]");
			expect(
				await sent(foldText("look"), foldText("closely"), note),
			).toBeUndefined();
			expect(await sent(foldText("look"), foldText("closely"))).toContain(
				"comparison=content",
			);
		}
	});

	test("the body of a stale result whose turn ended in a provider error", async () => {
		// From 19.0.1 the host replaces that body, which the plan cannot see.
		const stale = foldResult("call_gone", [foldText("nobody asked")], {
			details: { __synthetic: true, source: "assistant_stop_error" },
		});
		const messages = behindResult(model, stale);
		const body = await host.send(messages, model);
		expect(rowsOf(body)).toHaveLength(4);
		expect(outputOf(rowsOf(body).at(-1))).toContain("nobody asked");
		for (const [text, accepted] of [
			["nobody asked", true],
			[
				"Tool call was not executed because the provider stream ended with an error before the tool could run.",
				true,
			],
			["somebody asked", false],
		] as const)
			expect(
				difference(
					withOutput(body, (output) => output.replace("nobody asked", text)),
					messages,
					model,
				) === undefined,
			).toBe(accepted);
	});

	test("the layout of a guest's prompt, which hosts up to 19.3.0 rewrite", async () => {
		const messages = behindResult(
			model,
			foldCustom("collab-prompt", "first  \n\n\nsecond", {
				attribution: "user",
			}),
		);
		const body = await host.send(messages, model);
		const formatted = withOutput(body, (output) =>
			output.replace("first  \n\n\nsecond", "first\n\nsecond"),
		);
		expect(difference(formatted, messages, model, "19.3.0")).toBeUndefined();
		expect(difference(body, messages, model, "19.4.0")).toBeUndefined();
		const lost = withOutput(body, (output) => output.replace("second", ""));
		expect(difference(lost, messages, model, "19.3.0")).toContain(
			"comparison=content",
		);
	});

	test("a developer message that announces tools keeps its row from 19.7.0", async () => {
		const announced = {
			role: "developer",
			content: "tools",
			additionalTools: [{ name: "x" }],
		};
		const result = foldResult("call_1", [foldText("file body")]);
		const later = foldUser("later");
		expect(piOmpFoldedHistory([result, announced, later], "19.7.0")).toEqual([
			result,
			announced,
			later,
		]);
		expect(
			piOmpFoldedHistory([result, announced, later], "19.6.1"),
		).toHaveLength(1);
	});

	test("a message with provider history keeps its row, unless the plugin removes it", () => {
		const result = foldResult("call_1", [foldText("file body")]);
		const row = (role: string, type: string) => ({
			role,
			content: "text",
			providerPayload: { type },
		});
		for (const [message, rows] of [
			[row("user", "other"), 2],
			[row("developer", "openaiResponsesHistory"), 2],
			[row("user", "openaiResponsesHistory"), 1],
		] as const)
			expect(piOmpFoldedHistory([result, message])).toHaveLength(rows);
	});
});

describe("an extension's own API on Gemini 4", () => {
	const model = foldModel("extension-api");
	Reflect.deleteProperty(model, "compat");
	const messages = behindResult(model, foldUser("one"), foldUser("two"));

	test("is accepted when the extension hands the request to the host's converter", async () => {
		const differences: string[] = [];
		for (const [name, messages] of foldHistories(model, host.version)) {
			// The rows of a file mention are not modelled for an unknown API.
			if (name.includes("mentioned")) continue;
			const mismatch = difference(
				await host.send(messages, model),
				messages,
				model,
			);
			if (mismatch) differences.push(`${name}: ${mismatch}`);
		}
		expect(differences).toEqual([]);
	}, 60_000);

	test("is accepted when the extension sends a row for each message, but not half of each", async () => {
		const folded = await host.send(messages, model);
		const separate = await host.send(
			messages,
			foldModel("openai-completions", {}, { foldUserAfterToolResult: false }),
		);
		const roles = (body: Body) =>
			rowsOf(body).flatMap(({ role }) => (role === "system" ? [] : [role]));
		expect(roles(folded)).toEqual(["user", "assistant", "tool"]);
		expect(roles(separate)).toEqual([...roles(folded), "user", "user"]);
		expect(difference(folded, messages, model)).toBeUndefined();
		expect(difference(separate, messages, model)).toBeUndefined();
		const half = await host.send(
			behindResult(model, foldUser("one")),
			foldModel("openai-completions"),
		);
		half.messages.push(separate.messages.at(-1));
		expect(difference(half, messages, model)).toBeDefined();
	});
});

describe("the tail of a continued request", () => {
	const tails = [
		"openai-responses",
		"azure-openai-responses",
		"openai-codex-responses",
	] as const satisfies readonly FoldApi[];
	const items = (
		messages: FoldMessage[],
		model: FoldModel,
		version: string | undefined = host.version,
	) => {
		const start = messages.findIndex((row) => row.role === "assistant");
		const calls = messages[start].content as FoldMessage[];
		return piEncodeChainTail(
			piOmpVoiceRows(messages, version).slice(start + 1),
			messages[start],
			calls
				.filter((part) => part.type === "toolCall")
				.map((part) => ({ type: "function_call", call_id: part.id })),
			model as never,
			version,
		);
	};
	const sent = (messages: FoldMessage[], model: FoldModel): Body[] => {
		const all = host.items(host.convert(messages, model), model);
		return all.slice(
			all.findLastIndex((item) => item.type === "function_call") + 1,
		);
	};
	for (const api of tails)
		for (const compat of [{}, { wrapToolResultJson: true }])
			test(`${api}: is the host's, item for item ${JSON.stringify(compat)}`, () => {
				const differences: string[] = [];
				const folded = new Set<string>();
				for (const input of [["text", "image"], ["text"]]) {
					const model = foldModel(api, { input }, compat);
					for (const front of ["a result", "an empty result", "three results"])
						for (const [index, [name, row]] of Object.entries(
							FOLD_ROWS,
						).entries())
							for (const rows of [
								[row],
								[row, Object.values(FOLD_ROWS)[index % 12]],
							]) {
								const messages = stampFolds([
									...FOLD_FRONTS[front](model),
									...rows,
								]);
								const expected = items(messages, model);
								// No plan means the continuation is stopped, never accepted.
								if (!expected) continue;
								folded.add(name);
								const mismatch = piChainDeltaMismatch(
									expected,
									sent(messages, model),
								);
								if (mismatch)
									differences.push(`${name} behind ${front}: ${mismatch}`);
							}
				}
				expect(differences).toEqual([]);
				for (const name of [
					"typed text",
					"steered text",
					"text and image",
					"notice",
					"agent message with image",
					"voice request",
					"rich text",
					"steered rich text",
				])
					expect(folded).toContain(name);
			});

	test("differs from the tail of a host or model that does not fold", () => {
		const model = foldModel("openai-responses");
		const messages = behindResult(model, foldUser("next"));
		expect(items(messages, model)).toHaveLength(1);
		expect(items(messages, model, "19.0.1")).toHaveLength(2);
		const other = foldModel(
			"openai-responses",
			{},
			{ foldUserAfterToolResult: false },
		);
		expect(items(messages, other)).toHaveLength(2);
	});

	test("a changed text beside rich text is refused, in JSON too", () => {
		for (const compat of [{}, { wrapToolResultJson: true }]) {
			const model = foldModel("openai-responses", {}, compat);
			const rich = (word: string) =>
				behindResult(
					model,
					foldUser([foldText("see image")], {
						richText: ["see ", { type: "image", n: 1, ref: 1 }, word],
					}),
				);
			const expected = items(rich(' "there"'), model);
			expect(expected).toBeDefined();
			for (const [word, accepted] of [
				[' "there"', true],
				[' "here"', false],
			] as const)
				expect(
					piChainDeltaMismatch(expected ?? [], sent(rich(word), model)) ===
						undefined,
				).toBe(accepted);
		}
	});
});

test("audio a tool returned is expected in a row of its own, folded or not", async () => {
	for (const api of FOLD_APIS)
		for (const foldUserAfterToolResult of [true, false]) {
			const model = foldModel(
				api,
				{ input: ["text", "image", "audio"] },
				{ foldUserAfterToolResult },
			);
			const history = (audio: FoldMessage) =>
				stampFolds([
					foldUser("prompt"),
					foldAssistant(model, [foldCall("call_1")]),
					foldResult("call_1", [foldText("heard"), audio, FOLD_IMAGE]),
					foldAssistant(model, [foldText("done")]),
				]);
			const messages = history(FOLD_AUDIO);
			expect(
				difference(await host.send(messages, model), messages, model),
			).toBeUndefined();
			expect(
				difference(
					await host.send(history({ ...FOLD_AUDIO, data: "T1RIRVI=" }), model),
					messages,
					model,
				),
			).toContain("comparison=content");
		}
});

test("audio in a tool result has a row from 19.8.0 on Chat and 19.6.0 on Responses", () => {
	for (const [api, since, before] of [
		["openai-completions", "19.8.0", "19.7.1"],
		["openai-responses", "19.6.0", "19.5.1"],
	] as const) {
		const model = foldModel(api, { input: ["text", "image", "audio"] });
		const messages = behindResult(model, foldUser([FOLD_AUDIO]));
		const rows = (version: string) => {
			const prepared = plan(messages, model, version);
			return (prepared?.chatMessages ?? prepared?.responsesMessages)?.length;
		};
		expect(rows(since)).toBe(4);
		expect(rows(before)).toBe(3);
	}
});
