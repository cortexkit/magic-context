import { afterAll, describe, expect, test } from "bun:test";
import { createRequire } from "node:module";
import {
	customHostModel,
	customHosts,
	restoreOmpCustomHostEnvironment,
} from "./__tests__/omp-custom-host";
import {
	FOLD_AUDIO,
	FOLD_IMAGE,
	FOLD_ROWS,
	type FoldApi,
	type FoldMessage,
	type FoldModel,
	foldAssistant,
	foldCall,
	foldHistories,
	foldResult,
	foldText,
	foldUser,
	holdsMedia,
	stampFolds,
	toolImageHistories,
} from "./__tests__/omp-fold-shapes";
import { pinOmpLoggerFiles } from "./__tests__/omp-log-files";
import { piCheckPreparedDispatch } from "./pi-dispatch-acceptance";
import { piChatWritesBridges, piIsChatBridge } from "./pi-dispatch-chat-bridge";
import { logPiDispatchMismatch } from "./pi-dispatch-diagnostic";
import {
	type PiForeignEvidence,
	piForeignEvidence,
	piProtectPreparedRows,
} from "./pi-dispatch-foreign";
import {
	piPreparedStructureMismatch,
	preparePiDispatch,
} from "./pi-dispatch-structure";

// For Mistral's models Oh My Pi writes an assistant row of its own between a
// tool result and a user message. Its own converter builds every request that
// is accepted here, and those that are refused are changed copies of them.

afterAll(restoreOmpCustomHostEnvironment);

const TEXT = "I have processed the tool results.";
const BRIDGE = { role: "assistant", content: TEXT };
const host = customHosts[2];
type Host = (typeof customHosts)[number];
type Body = Awaited<ReturnType<Host["send"]>>;

const bridgeModel = (
	api: FoldApi = "openai-completions",
	input: readonly string[] = ["text", "image", "audio"],
	compat: FoldMessage = {},
): FoldModel => {
	const base = customHostModel(api);
	return customHostModel(api, {
		provider: "mistral",
		id: "mistral-fixture",
		identity: { class: "mistral" },
		input,
		compat: {
			...base.compat,
			supportsDeveloperRole: false,
			requiresAssistantAfterToolResult: true,
			...compat,
		},
	});
};
const plan = (messages: FoldMessage[], model: FoldModel, version: string) =>
	preparePiDispatch(messages, model as never, true, "/fixture", version)
		.structure;
const difference = (
	body: Body,
	messages: FoldMessage[],
	model: FoldModel,
	version = host.version,
) => piPreparedStructureMismatch(body, plan(messages, model, version));
const isBridge = (row: Body) => row.content === TEXT;
/** The roles of a request's rows behind the instructions, `bridge` for the row in question. */
const outline = (body: Body): string[] =>
	body.messages
		.filter((row: Body) => row.role !== "system")
		.map((row: Body) => (isBridge(row) ? "bridge" : row.role));

const model = bridgeModel();
const prompt = foldUser([foldText("prompt")]);
const steer = foldUser([foldText("and be quick")], { steering: true });
const blank = foldUser(" \n");
const answer = foldAssistant(model, [foldText("done")]);
const step = (...contents: unknown[][]): FoldMessage[] => [
	foldAssistant(
		model,
		contents.map((_, index) => foldCall(`call_${index}`)),
	),
	...contents.map((content, index) => foldResult(`call_${index}`, content)),
];
const text = [foldText("file body")];
const picture = [foldText("a picture"), FOLD_IMAGE];
const sound = [foldText("a talk"), FOLD_AUDIO];

const cases: Record<string, [FoldMessage[], string[]]> = {
	"a steer after a result": [
		[prompt, ...step(text), steer, answer],
		["user", "assistant", "tool", "bridge", "user", "assistant"],
	],
	"a steer after two results": [
		[prompt, ...step(text, text), steer],
		["user", "assistant", "tool", "tool", "bridge", "user"],
	],
	"a steer behind a blank message": [
		[prompt, ...step(text), blank, steer, answer],
		["user", "assistant", "tool", "bridge", "bridge", "user", "assistant"],
	],
	"a blank message alone": [
		[prompt, ...step(text), blank, answer],
		["user", "assistant", "tool", "bridge", "assistant"],
	],
	"a steer behind an empty answer": [
		[prompt, ...step(text), foldAssistant(model, []), steer],
		["user", "assistant", "tool", "bridge", "user"],
	],
	"a result with an image at the end": [
		[prompt, ...step(picture)],
		["user", "assistant", "tool", "bridge", "user"],
	],
	"a result with an image, then a steer": [
		[prompt, ...step(picture), steer],
		["user", "assistant", "tool", "bridge", "user", "user"],
	],
	"a result with an image, then a blank message and a steer": [
		[prompt, ...step(text, picture), blank, steer],
		["user", "assistant", "tool", "tool", "bridge", "user", "user"],
	],
	"a result with audio, then a steer": [
		[prompt, ...step(sound), steer],
		["user", "assistant", "tool", "bridge", "user", "user"],
	],
	"a result with both, then an answer": [
		[prompt, ...step([...picture, FOLD_AUDIO]), answer],
		["user", "assistant", "tool", "bridge", "user", "assistant"],
	],
	"a result at the end": [
		[prompt, ...step(text)],
		["user", "assistant", "tool"],
	],
	"a shell command after a result": [
		[prompt, ...step(text), FOLD_ROWS["shell command"]],
		["user", "assistant", "tool", "bridge", "user"],
	],
	"a shell command kept from the model": [
		[prompt, ...step(text), FOLD_ROWS["excluded shell command"], answer],
		["user", "assistant", "tool", "assistant"],
	],
	"a Python run after a result": [
		[prompt, ...step(text), FOLD_ROWS["python run"]],
		["user", "assistant", "tool", "bridge", "user"],
	],
	"a notice after a result": [
		[prompt, ...step(text), FOLD_ROWS.notice, steer],
		["user", "assistant", "tool", "bridge", "user", "user"],
	],
	"a result nobody asked for": [
		[prompt, ...step(text), foldResult("call_gone", text), answer],
		["user", "assistant", "tool", "bridge", "user", "assistant"],
	],
	"a steer behind every step": [
		[
			prompt,
			...[1, 2, 3].flatMap((at) => [
				foldAssistant(model, [foldCall(`call_${at}`)]),
				foldResult(`call_${at}`, text),
				steer,
			]),
		],
		[
			"user",
			...[1, 2, 3].flatMap(() => ["assistant", "tool", "bridge", "user"]),
		],
	],
};

describe("the row between a tool result and a user message", () => {
	for (const [name, [history, rows]] of Object.entries(cases))
		test(`is expected where the host writes it: ${name}`, async () => {
			const messages = stampFolds(history);
			const body = await host.send(messages, model);
			expect(outline(body)).toEqual(rows);
			for (const row of body.messages.filter(isBridge))
				expect(row).toEqual(BRIDGE);
			expect(difference(body, messages, model)).toBeUndefined();
		});

	for (const candidate of customHosts)
		for (const api of ["openai-completions", "openrouter"] as const)
			for (const [label, input] of [
				["media", ["text", "image", "audio"]],
				["text", ["text"]],
			] as const)
				test(`${candidate.version} ${api}, a ${label} model: every shape is predicted`, async () => {
					const reader = bridgeModel(api, input);
					const differences: string[] = [];
					let compared = 0;
					let bridged = 0;
					for (const [name, messages] of [
						...foldHistories(reader, candidate.version),
						...toolImageHistories(reader),
					]) {
						// File mentions are not modelled for OpenRouter, and the older hosts
						// have no audio or video blocks.
						if (api === "openrouter" && name.includes("mentioned")) continue;
						if (candidate !== host && holdsMedia(name)) continue;
						const body = await candidate.send(messages, reader);
						compared++;
						if (body.messages.some(isBridge)) bridged++;
						const mismatch = difference(
							body,
							messages,
							reader,
							candidate.version,
						);
						if (mismatch) differences.push(`${name}: ${mismatch}`);
					}
					expect(differences).toEqual([]);
					expect(compared).toBeGreaterThan(1500);
					expect(bridged).toBeGreaterThan(1000);
				}, 60_000);

	test("17.1.7, the oldest supported host, writes the same row", async () => {
		// Its log goes into the throwaway home the host fixture has set.
		await pinOmpLoggerFiles(String(process.env.HOME), ["omp-pi-ai-171"]);
		const { convertMessages } = await import(
			createRequire(import.meta.url)
				.resolve("omp-pi-ai-171/package.json")
				.replace(/package\.json$/, "src/providers/openai-completions.ts")
		);
		const reader = bridgeModel("openai-completions", ["text", "image"]);
		let bridged = 0;
		for (const history of [
			[prompt, ...step(text), foldUser("go on")],
			[prompt, ...step(text, text), blank, foldUser("go on"), answer],
			[prompt, ...step(picture), blank, foldUser("go on")],
			[prompt, ...step(picture), answer],
			[prompt, ...step(text)],
		]) {
			const messages = stampFolds(history);
			const body = {
				messages: convertMessages(
					reader,
					{ systemPrompt: ["system"], messages: structuredClone(messages) },
					reader.compat,
				),
			};
			bridged += body.messages.filter(isBridge).length;
			expect(difference(body, messages, reader, "17.1.7")).toBeUndefined();
		}
		expect(bridged).toBe(5);
	});

	test("the installed catalogue asks for it on Mistral's own models", async () => {
		const catalogue = await import(
			Bun.resolveSync("@oh-my-pi/pi-catalog/models", host.agent)
		);
		const models = catalogue.getBundledModels("mistral");
		expect(models.length).toBeGreaterThan(5);
		for (const entry of models) {
			expect(entry.api).toBe("openai-completions");
			expect(piChatWritesBridges(entry)).toBe(true);
			const messages = stampFolds([
				foldUser([foldText("prompt")]),
				foldAssistant(entry, [foldCall("call_1")]),
				foldResult("call_1", text),
				steer,
			]);
			const body = await host.send(messages, entry);
			expect(body.messages.filter(isBridge)).toHaveLength(1);
			expect(difference(body, messages, entry)).toBeUndefined();
		}
	});
});

test("a row with anything beside that text is somebody's message", () => {
	expect(piIsChatBridge({ ...BRIDGE })).toBe(true);
	for (const more of [
		{ tool_calls: [] },
		{ reasoning_content: "" },
		{ name: "helper" },
	])
		expect(piIsChatBridge({ ...BRIDGE, ...more })).toBe(false);
	expect(piIsChatBridge({ content: TEXT })).toBe(false);
	expect(piIsChatBridge(TEXT)).toBe(false);
});

describe("a request with that row anywhere else is refused", () => {
	const messages = stampFolds([prompt, ...step(text), steer, answer]);
	const pictured = stampFolds([prompt, ...step(picture), steer, answer]);
	type Change = (rows: Body[], at: number) => Body[];
	const changes: Record<string, Change> = {
		missing: (rows, at) => rows.toSpliced(at, 1),
		twice: (rows, at) => rows.toSpliced(at, 0, BRIDGE),
		"in front of the result": (rows, at) =>
			rows.toSpliced(at, 1).toSpliced(at - 1, 0, BRIDGE),
		"behind the user message": (rows, at) =>
			rows.toSpliced(at, 1).toSpliced(at + 1, 0, BRIDGE),
		"at the end as well": (rows) => [...rows, BRIDGE],
		"at the start as well": (rows) => rows.toSpliced(1, 0, BRIDGE),
		"in other words": (rows, at) =>
			rows.with(at, { ...BRIDGE, content: "I have read the tool results." }),
		"with more text": (rows, at) =>
			rows.with(at, { ...BRIDGE, content: `${TEXT} And more.` }),
		"as a list of parts": (rows, at) =>
			rows.with(at, { ...BRIDGE, content: [foldText(TEXT)] }),
		"with a tool call": (rows, at) =>
			rows.with(at, {
				...BRIDGE,
				tool_calls: [
					{
						id: "call_9",
						type: "function",
						function: { name: "read", arguments: "{}" },
					},
				],
			}),
		"from the user": (rows, at) => rows.with(at, { ...BRIDGE, role: "user" }),
	};
	for (const [label, history] of [
		["a text result", messages],
		["a result with an image", pictured],
	] as const)
		for (const [name, change] of Object.entries(changes))
			test(`${name}, behind ${label}`, async () => {
				const body = await host.send(history, model);
				const at = body.messages.findIndex(isBridge);
				expect(difference(body, history, model)).toBeUndefined();
				expect(
					difference(
						{ ...body, messages: change(body.messages, at) },
						history,
						model,
					),
				).toBeDefined();
			});

	test("for a model that does not need it", async () => {
		const body = await host.send(messages, model);
		const other = bridgeModel("openai-completions", undefined, {
			requiresAssistantAfterToolResult: false,
		});
		expect(difference(body, messages, other)).toContain("comparison=role");
		// The other way round, a request without the row is not one for Mistral.
		const plain = await host.send(messages, other);
		expect(outline(plain)).not.toContain("bridge");
		expect(difference(plain, messages, other)).toBeUndefined();
		expect(difference(plain, messages, model)).toContain("comparison=role");
	});

	test("and the diagnostic shows the expected row by its length", async () => {
		const body = await host.send(messages, model);
		const without = {
			...body,
			messages: body.messages.filter((row: Body) => !isBridge(row)),
		};
		const prepared = plan(messages, model, host.version);
		const mismatch = piPreparedStructureMismatch(without, prepared) ?? "";
		const lines: string[] = [];
		logPiDispatchMismatch(without, prepared, mismatch, (line) =>
			lines.push(line),
		);
		expect(lines[0]).toContain(
			`expectedCurrent role=assistant parts=1 kinds=1 chars=${TEXT.length}`,
		);
	});
});

describe("images the host drops because the provider takes only so many", () => {
	test("take the row in front of them along", async () => {
		const { clampProviderContextImages } = await import(
			`${host.agent}src/session/provider-image-budget.ts`
		);
		const image = (at: number) => ({
			...FOLD_IMAGE,
			data: Buffer.from(`image ${at}`).toString("base64"),
		});
		const turn = (at: number, ...behind: FoldMessage[]) => [
			foldAssistant(model, [foldCall(`call_${at}`)]),
			foldResult(`call_${at}`, [foldText("a picture"), image(at)]),
			...behind,
		];
		// Behind the images that go: nothing, an answer, a message, blank ones.
		const history = stampFolds([
			prompt,
			...turn(1),
			...turn(2, steer),
			...turn(3, blank),
			...turn(4, blank, steer),
			...Array.from({ length: 30 }, (_, index) => turn(index + 5)).flat(),
		]);
		const { messages } = clampProviderContextImages(
			{ messages: host.convert(history, model) },
			model,
		);
		const images = (rows: unknown) =>
			JSON.stringify(rows).split('"type":"image"').length - 1;
		const kept = images(messages);
		expect(kept).toBeGreaterThan(0);
		expect(kept).toBeLessThan(30);
		const body = await host.encode(messages, model);
		expect(outline(body).slice(0, 14)).toEqual([
			"user",
			"assistant",
			"tool",
			"assistant",
			"tool",
			"bridge",
			"user",
			"assistant",
			"tool",
			"bridge",
			"assistant",
			"tool",
			"bridge",
			"bridge",
		]);
		expect(difference(body, history, model)).toBeUndefined();
		const at = body.messages.findIndex(isBridge);
		expect(
			difference(
				{ ...body, messages: body.messages.toSpliced(at, 1) },
				history,
				model,
			),
		).toBeDefined();
	});
});

describe("a message that was not prepared", () => {
	const settled: Record<string, FoldMessage[]> = {
		"at the end": [prompt, ...step(text)],
		"in front of the next step": [
			prompt,
			...step(text),
			foldAssistant(model, [foldCall("call_9")]),
			foldResult("call_9", text),
		],
		"in front of a steer": [prompt, ...step(text), steer, answer],
		"in front of a blank message and a steer": [
			prompt,
			...step(text),
			blank,
			steer,
		],
		"in front of a blank message": [prompt, ...step(text), blank, answer],
		"behind the images of a result": [prompt, ...step(picture), answer],
	};
	const behindFirstResult = (rows: unknown[], ...added: FoldMessage[]) => {
		const at = (rows as FoldMessage[]).findIndex(
			(row) => row.role === "toolResult",
		);
		return rows.toSpliced(at + 1, 0, ...added) as FoldMessage[];
	};
	for (const [name, history] of Object.entries(settled)) {
		const messages = stampFolds(history);

		test(`the host's date reminder ${name}`, async () => {
			const converted = host.convert(messages, model);
			const results = converted.findIndex((row) => row.role === "toolResult");
			const injector = host.reminders();
			const context = (rows: unknown[]) => ({
				systemPrompt: ["system"],
				messages: rows,
			});
			// The day changes while the tool runs, so the reminder of the new day
			// goes behind the tool result and stays there.
			injector.transform(
				context(converted.slice(0, results)),
				"2026-01-01",
				"/fixture",
			);
			injector.transform(
				context(converted.slice(0, results + 1)),
				"2026-01-02",
				"/fixture",
			);
			const { messages: sent } = injector.transform(
				context(converted),
				"2026-01-02",
				"/fixture",
			);
			expect(sent).toHaveLength(converted.length + 1);
			const body = await host.encode(sent, model);
			const at = body.messages.findIndex((row: Body) =>
				String(row.content).includes("Today: 2026-01-02"),
			);
			expect(isBridge(body.messages[at - 1])).toBe(!name.includes("images"));
			expect(difference(body, messages, model)).toBeUndefined();
			for (const rows of [
				body.messages.toSpliced(at - 1, 0, BRIDGE, BRIDGE),
				body.messages.toSpliced(at + 1, 0, BRIDGE),
			])
				expect(
					difference({ ...body, messages: rows }, messages, model),
				).toBeDefined();
		});

		test(`another extension's message ${name}`, async () => {
			const entries = messages.map((message, index) => ({
				type: "message",
				id: `entry-${index}`,
				message,
			}));
			const prepared = plan(messages, model, host.version);
			const check = (body: Body) => {
				const evidence = piForeignEvidence(
					entries,
					messages,
				) as PiForeignEvidence;
				piProtectPreparedRows(evidence, messages, prepared);
				return piCheckPreparedDispatch(body, prepared, evidence);
			};
			const added = foldUser("extra note from another extension");
			const body = await host.send(behindFirstResult(messages, added), model);
			const result = check(body);
			expect(result.mismatch).toBeUndefined();
			expect(result.foreign?.count).toBe(1);
			const at = body.messages.findIndex(
				(row: Body) => row.content === added.content,
			);
			// One more could belong to a blank message in front of it, two cannot.
			expect(
				check({
					...body,
					messages: body.messages.toSpliced(at, 0, BRIDGE, BRIDGE),
				}).mismatch,
			).toBeDefined();
			expect(
				check({
					...body,
					messages: body.messages.toSpliced(at + 1, 0, {
						role: "assistant",
						content: "an answer nobody gave",
					}),
				}).mismatch,
			).toBeDefined();
		});
	}

	test("four of them behind four results are still four", async () => {
		const messages = stampFolds([
			prompt,
			...[1, 2, 3, 4, 5].flatMap((at) => [
				foldAssistant(model, [foldCall(`call_${at}`)]),
				foldResult(`call_${at}`, text),
			]),
		]);
		const entries = messages.map((message, index) => ({
			type: "message",
			id: `entry-${index}`,
			message,
		}));
		const prepared = plan(messages, model, host.version);
		const send = async (count: number) => {
			const evidence = piForeignEvidence(
				entries,
				messages,
			) as PiForeignEvidence;
			piProtectPreparedRows(evidence, messages, prepared);
			let results = 0;
			return piCheckPreparedDispatch(
				await host.send(
					messages.flatMap((message) =>
						message.role === "toolResult" && results++ < count
							? [message, foldUser(`note ${results}`)]
							: [message],
					),
					model,
				),
				prepared,
				evidence,
			);
		};
		const four = await send(4);
		expect(four.mismatch).toBeUndefined();
		expect(four.foreign?.count).toBe(4);
		expect((await send(5)).mismatch).toContain("reason=limit");
	});
});
