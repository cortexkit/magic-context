import { afterAll, describe, expect, test } from "bun:test";
import {
	customHosts,
	restoreOmpCustomHostEnvironment,
} from "./__tests__/omp-custom-host";
import {
	FOLD_AUDIO,
	FOLD_IMAGE,
	FOLD_ROWS,
	FOLD_VIDEO,
	type FoldMessage,
	type FoldModel,
	foldAssistant,
	foldCall,
	foldModel,
	foldResult,
	foldText,
	foldUser,
	stampFolds,
} from "./__tests__/omp-fold-shapes";
import { piCheckPreparedDispatch } from "./pi-dispatch-acceptance";
import {
	piForeignEvidence,
	piProtectPreparedRows,
} from "./pi-dispatch-foreign";
import {
	piDispatchRowCount,
	piPreparedDispatchRowLimit,
	piPreparedStructureMismatch,
	preparePiDispatch,
} from "./pi-dispatch-structure";

// Single rules behind the prediction of folded messages, each with the request
// that only this rule gets right.

afterAll(restoreOmpCustomHostEnvironment);

const host = customHosts[2];
type Body = Awaited<ReturnType<typeof host.send>>;
const plan = (messages: FoldMessage[], model: FoldModel) =>
	preparePiDispatch(messages, model as never, true, "/fixture", host.version)
		.structure;
const difference = (body: Body, messages: FoldMessage[], model: FoldModel) =>
	piPreparedStructureMismatch(body, plan(messages, model));
/** A turn with one call for each result, and what follows them. */
const turn = (
	model: FoldModel,
	results: unknown[][],
	...rows: FoldMessage[]
): FoldMessage[] =>
	stampFolds([
		foldUser([foldText("prompt")]),
		foldAssistant(
			model,
			results.map((_, index) => foldCall(`call_${index + 1}`)),
		),
		...results.map((content, index) =>
			foldResult(`call_${index + 1}`, content),
		),
		...rows,
	]);
const image = (data: string) => ({ ...FOLD_IMAGE, data });

test("images the host drops from a row with audio are the oldest", async () => {
	const model = foldModel("openai-completions", {
		input: ["text", "image", "audio"],
	});
	const messages = turn(model, [
		[foldText("got"), FOLD_AUDIO, image("T05F"), image("VFdP")],
	]);
	const note = foldText("[1 image omitted: provider image limit]");
	const without = (kept: string) =>
		host
			.send(
				turn(model, [[foldText("got"), FOLD_AUDIO, image(kept), note]]),
				model,
			)
			.then((body) => difference(body, messages, model));
	expect(await without("VFdP")).toBeUndefined();
	expect(await without("T05F")).toBeDefined();
});

test("audio of several results in a row stands in one message behind the last", async () => {
	for (const api of ["openai-responses", "openai-codex-responses"] as const) {
		const model = foldModel(api, { input: ["text", "image", "audio"] });
		const messages = turn(model, [
			[foldText("one"), FOLD_AUDIO],
			[foldText("two"), { ...FOLD_AUDIO, data: "T1RIRVI=" }],
		]);
		const body = await host.send(messages, model);
		expect(difference(body, messages, model)).toBeUndefined();
		// The same parts, each message right behind its own result.
		const rows: Body[] = body.input;
		const audio = rows.at(-1);
		expect(audio.content).toHaveLength(4);
		const apart = [
			...rows.slice(0, -2),
			{ ...audio, content: audio.content.slice(0, 2) },
			rows.at(-2),
			{ ...audio, content: audio.content.slice(2) },
		];
		expect(
			difference({ ...body, input: apart }, messages, model),
		).toBeDefined();
	}
});

test("audio of a kind Chat Completions cannot carry has no message of its own", async () => {
	const model = foldModel("openai-completions", {
		input: ["text", "image", "audio"],
	});
	const messages = turn(model, [
		[foldText("heard"), { ...FOLD_AUDIO, mimeType: "audio/ogg" }],
	]);
	const body = await host.send(messages, model);
	expect(body.messages.at(-1).role).toBe("tool");
	expect(difference(body, messages, model)).toBeUndefined();
	const mp3 = turn(model, [[foldText("heard"), FOLD_AUDIO]]);
	expect(
		difference(await host.send(mp3, model), messages, model),
	).toBeDefined();
});

test("a model that reads videos is sent no preview image of them", async () => {
	for (const supportsVideoRead of [true, false]) {
		const model = foldModel(
			"openai-responses",
			{},
			{ foldUserAfterToolResult: false, supportsVideoRead },
		);
		const history = (...blocks: FoldMessage[]) =>
			stampFolds([
				foldUser([foldText("prompt"), FOLD_IMAGE]),
				foldAssistant(model, [foldText("done")]),
				foldUser([foldText("see this"), ...blocks]),
			]);
		const messages = history(FOLD_VIDEO);
		const body = await host.send(messages, model);
		expect(JSON.stringify(body.input).split("input_image")).toHaveLength(
			supportsVideoRead ? 2 : 3,
		);
		expect(difference(body, messages, model)).toBeUndefined();
		expect(
			difference(
				await host.send(history(FOLD_VIDEO.preview, FOLD_VIDEO.preview), model),
				messages,
				model,
			),
		).toContain("comparison=image count");
	}
});

describe("the text of a folded message", () => {
	const model = foldModel("openai-completions");
	const withOutputs = (body: Body, ...texts: string[]): Body => {
		const copy = structuredClone(body);
		for (const row of copy.messages)
			if (row.role === "tool") row.content = texts.shift();
		return copy;
	};

	test("one placeholder stands for one secret in the whole request", async () => {
		const first = `ghp_${"a1B2".repeat(9)}`;
		const other = `ghp_${"c3D4".repeat(9)}`;
		const steps = (second: string) =>
			stampFolds([
				...turn(model, [[foldText("one")]], foldUser(`use ${first} here`)),
				foldAssistant(model, [foldCall("call_9")]),
				foldResult("call_9", [foldText("two")]),
				foldUser(`and ${second} there`),
			]);
		const sent = async (second: string, placeholder: string) => {
			const messages = steps(second);
			return difference(
				withOutputs(
					await host.send(messages, model),
					"one\nuse $$ABCD:L$$ here",
					`two\nand ${placeholder} there`,
				),
				messages,
				model,
			);
		};
		expect(await sent(first, "$$ABCD:L$$")).toBeUndefined();
		expect(await sent(other, "$$EFGH:L$$")).toBeUndefined();
		expect(await sent(other, "$$ABCD:L$$")).toContain("comparison=content");
	});

	test("only the host's own JSON wrapper is opened, not a tool's object", async () => {
		const messages = turn(model, [[foldText("file body")]], foldUser("go on"));
		const body = await host.send(messages, model);
		const sent = (output: unknown) =>
			difference(withOutputs(body, JSON.stringify(output)), messages, model);
		expect(sent({ output: "file body\ngo on" })).toBeUndefined();
		expect(sent({ output: "file body\ngo on", status: "ok" })).toContain(
			"comparison=content",
		);
	});

	test("a block of an unknown kind leaves the text uncompared", async () => {
		const messages = turn(
			model,
			[[foldText("file body")]],
			foldUser([foldText("go on"), { type: "future", value: 1 }]),
		);
		const body = await host.send(messages, model);
		expect(body.messages.at(-1).content).toContain("go on");
		expect(difference(body, messages, model)).toBeUndefined();
	});
});

describe("an extension's own API that hands the request to the host's Chat converter", () => {
	const model = foldModel("extension-api", { provider: "another-extension" });
	Reflect.deleteProperty(model, "compat");

	test("the row limit holds the message the host writes for tool images", async () => {
		const messages = turn(model, [[foldText("a picture"), FOLD_IMAGE]]);
		const prepared = plan(messages, model);
		const body = await host.send(messages, model);
		expect(prepared?.messages).toHaveLength(3);
		expect(piDispatchRowCount(body, prepared)).toBe(4);
		expect(piPreparedDispatchRowLimit(prepared)).toBe(4);
	});

	test("a date reminder has to name the session's folder", async () => {
		const messages = stampFolds([
			foldUser([foldText("prompt")]),
			foldAssistant(model, [foldText("done")]),
			foldUser([foldText("next")]),
		]);
		const reminded = async (cwd: string) => {
			const { messages: sent } = host
				.reminders()
				.transform(
					{ systemPrompt: ["system"], messages: host.convert(messages, model) },
					"2026-01-01",
					cwd,
				);
			// The host's later form of it: a developer message of its own.
			const [first, ...rest] = sent;
			const [reminder, ...content] = first.content;
			return difference(
				await host.encode(
					[
						{ ...first, content },
						...rest,
						{ role: "developer", content: reminder.text, timestamp: 9 },
					],
					model,
				),
				messages,
				model,
			);
		};
		expect(await reminded("/fixture")).toBeUndefined();
		expect(await reminded("/elsewhere")).toBeDefined();
	});

	test("the user's own compat settings shape the request", async () => {
		const configured = {
			...model,
			compatConfig: { requiresAssistantAfterToolResult: true },
		};
		const messages = turn(
			configured,
			[[foldText("file body")]],
			foldAssistant(configured, [foldText("done")]),
			foldUser("next"),
		);
		expect(
			difference(await host.send(messages, configured), messages, configured),
		).toBeUndefined();
	});

	test("a row of another extension beside a folded history is told from the prepared ones", async () => {
		const FOREIGN = "Superpowers bootstrap: use your skills.";
		const messages = turn(
			model,
			[[foldText("file body")]],
			foldAssistant(model, [foldText("done")]),
			FOLD_ROWS["steered skill"],
			foldUser([foldText("next")]),
		);
		const { structure } = preparePiDispatch(
			messages,
			model as never,
			true,
			"/fixture",
			host.version,
		);
		const evidence = piForeignEvidence(
			messages.map((message, index) => ({
				...(message.role === "custom"
					? { ...message, type: "custom_message" }
					: { type: "message", message }),
				id: `e${index}`,
			})),
			messages,
		);
		piProtectPreparedRows(evidence, messages, structure);
		const check = async (added: string) =>
			piCheckPreparedDispatch(
				await host.send(
					messages.toSpliced(4, 0, foldUser([foldText(added)])),
					model,
				),
				structure,
				evidence,
			);
		expect((await check(FOREIGN)).mismatch).toBeUndefined();
		expect((await check(FOREIGN)).foreign?.count).toBe(1);
		// A copy of what the session holds is no other extension's row.
		expect((await check("next")).mismatch).toBeDefined();
	});
});
