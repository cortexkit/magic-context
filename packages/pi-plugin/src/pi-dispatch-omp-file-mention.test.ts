import { afterAll, describe, expect, test } from "bun:test";
import {
	CUSTOM_HOST_APIS,
	type CustomHostModel,
	customHostModel,
	customHosts,
	restoreOmpCustomHostEnvironment,
} from "./__tests__/omp-custom-host";
import {
	FOLD_AUDIO,
	FOLD_IMAGE,
	FOLD_VIDEO,
	foldText,
	stampFolds,
} from "./__tests__/omp-fold-shapes";
import { piCheckPreparedDispatch } from "./pi-dispatch-acceptance";
import {
	piForeignEvidence,
	piProtectPreparedRows,
} from "./pi-dispatch-foreign";
import {
	piPreparedStructureMismatch,
	preparePiDispatch,
} from "./pi-dispatch-structure";

// Which row Oh My Pi puts a mentioned file into: one row for text files, one
// for files with an image and, from 19.6.0, with audio or video.

afterAll(restoreOmpCustomHostEnvironment);

type Message = Record<string, unknown>;
const host = customHosts[2];
const files: Record<string, Message> = {
	text: { path: "/fixture/a.md", content: "a text" },
	"empty text": { path: "/fixture/b.md" },
	image: { path: "/fixture/a.png", content: "size", image: FOLD_IMAGE },
	audio: { path: "/fixture/a.mp3", content: "length", audio: FOLD_AUDIO },
	video: {
		path: "/fixture/a.mp4",
		content: "frames",
		image: { ...FOLD_VIDEO.preview, kept: "/fixture/a.mp4" },
		video: FOLD_VIDEO,
	},
	"video without a preview": {
		path: "/fixture/b.mp4",
		content: "frames",
		video: { ...FOLD_VIDEO, preview: undefined },
	},
};
const mixtures: string[][] = Object.keys(files).flatMap((first) => [
	[first],
	...Object.keys(files).map((second) => [first, second]),
	["text", first, "audio", "image"],
	[first, "video", "text", "video"],
]);
const history = (model: CustomHostModel, ...rows: Message[]) =>
	stampFolds([
		{ role: "user", content: [foldText("§1§ look"), FOLD_IMAGE] },
		...rows,
		{
			role: "assistant",
			api: model.api,
			provider: model.provider,
			model: model.id,
			stopReason: "stop",
			usage: {},
			content: [foldText("answer")],
		},
		{ role: "user", content: "§3§ next" },
	]);
const mention = (names: string[]): Message => ({
	role: "fileMention",
	files: names.map((name) => files[name]),
});
const plan = (messages: Message[], model: CustomHostModel, version?: string) =>
	preparePiDispatch(messages, model as never, true, undefined, version)
		.structure;

describe("mentioned files of every kind", () => {
	for (const api of CUSTOM_HOST_APIS.filter(host.supports))
		test(`${api}: are expected in the host's rows`, async () => {
			const differences: string[] = [];
			for (const input of [["text", "image"], ["text"]]) {
				const model = customHostModel(api, { input });
				for (const names of mixtures) {
					const messages = history(model, mention(names));
					const body = await host.send(messages, model);
					for (const version of [host.version, "19.6.0", undefined]) {
						const mismatch = piPreparedStructureMismatch(
							body,
							plan(messages, model, version),
						);
						if (mismatch) differences.push(`${names}: ${mismatch}`);
					}
				}
			}
			expect(differences).toEqual([]);
		});

	test("a text file beside audio is one row more from 19.6.0", async () => {
		const model = customHostModel("anthropic-messages");
		const messages = history(model, mention(["text", "audio"]));
		const body = await host.send(messages, model);
		expect(plan(messages, model, "19.6.0")?.messages).toHaveLength(5);
		expect(plan(messages, model, "19.5.1")?.messages).toHaveLength(4);
		expect(
			piPreparedStructureMismatch(body, plan(messages, model, "19.5.1")),
		).toContain("comparison=role");
		// Without the audio file the host sends no row for it.
		expect(
			piPreparedStructureMismatch(
				await host.send(history(model, mention(["text"])), model),
				plan(messages, model, host.version),
			),
		).toContain("comparison=role");
	});

	test("a row another extension added beside them is told apart", async () => {
		const added = {
			role: "user",
			content: "Superpowers bootstrap: use your skills. Not session history.",
		};
		for (const api of ["openai-completions", "anthropic-messages"] as const) {
			const model = customHostModel(api, { input: ["text", "image", "audio"] });
			for (const names of [["text", "audio"], ["audio"], ["video", "text"]]) {
				const messages = history(model, mention(names));
				const structure = plan(messages, model, host.version);
				const evidence = piForeignEvidence(
					messages.map((message, index) => ({
						type: "message",
						id: `e${index}`,
						message,
					})),
					messages,
				);
				piProtectPreparedRows(evidence, messages, structure);
				const sent = await host.send(
					history(model, mention(names), added),
					model,
				);
				const { mismatch, foreign } = piCheckPreparedDispatch(
					sent,
					structure,
					evidence,
				);
				expect(mismatch).toBeUndefined();
				expect(foreign?.count).toBe(1);
			}
		}
	});
});
