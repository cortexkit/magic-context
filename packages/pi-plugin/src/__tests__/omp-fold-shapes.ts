import { customHostModel } from "./omp-custom-host";

/*
 * Histories in which something follows a tool result, for the comparison of the
 * plugin's expectation with the requests Oh My Pi builds. Kept apart from the
 * tests so that other published versions can be compared with the same shapes.
 */

export type FoldMessage = Record<string, unknown>;
export type FoldApi = Parameters<typeof customHostModel>[0];

export const foldText = (value: string) => ({ type: "text", text: value });
export const FOLD_IMAGE = {
	type: "image",
	mimeType: "image/png",
	data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAusB9Wl6n1IAAAAASUVORK5CYII=",
};
export const FOLD_AUDIO = {
	type: "audio",
	mimeType: "audio/mpeg",
	data: "SUQzBAAAAAAAI1RTU0UAAAA=",
	sourcePath: "/fixture/talk.mp3",
};
export const FOLD_VIDEO = {
	type: "video",
	videoId: "vid_m_fixture",
	sourcePath: "/fixture/clip.mp4",
	mimeType: "video/mp4",
	preview: { ...FOLD_IMAGE, data: "UFJFVklFVw==" },
};

/** The image a tool returned; another one than the messages carry. */
const RESULT_IMAGE = { ...FOLD_IMAGE, data: "UkVTVUxU" };

/** The APIs for which the host's model catalogue writes the switch. */
export const FOLD_APIS = [
	"openai-completions",
	"openrouter",
	"openai-responses",
	"azure-openai-responses",
	"openai-codex-responses",
] as const satisfies readonly FoldApi[];

/** A Gemini 4 model as the host hands it to extensions. */
export function foldModel(
	api: FoldApi,
	overrides: FoldMessage = {},
	compat: FoldMessage = {},
) {
	const base = customHostModel(api);
	return customHostModel(api, {
		id: "google/gemini-4-carbon",
		identity: { class: "gemini", family: "carbon", revision: "4.0.0" },
		...overrides,
		compat: { ...base.compat, foldUserAfterToolResult: true, ...compat },
	});
}
export type FoldModel = ReturnType<typeof foldModel>;

export const foldUser = (
	content: unknown,
	extra: FoldMessage = {},
): FoldMessage => ({ role: "user", content, ...extra });
export const foldCustom = (
	customType: string,
	content: unknown,
	extra: FoldMessage = {},
): FoldMessage => ({
	role: "custom",
	customType,
	content,
	display: true,
	attribution: "agent",
	...extra,
});
export const foldAssistant = (
	model: FoldModel,
	content: unknown[],
	extra: FoldMessage = {},
): FoldMessage => ({
	role: "assistant",
	api: model.api,
	provider: model.provider,
	model: model.id,
	stopReason: content.some((part) => (part as FoldMessage).type === "toolCall")
		? "toolUse"
		: "stop",
	usage: {},
	content,
	...extra,
});
export const foldCall = (id: string) => ({
	type: "toolCall",
	id,
	name: "read",
	arguments: {},
});
export const foldResult = (
	id: string,
	content: unknown[],
	extra: FoldMessage = {},
): FoldMessage => ({
	role: "toolResult",
	toolCallId: id,
	toolName: "read",
	content,
	isError: false,
	...extra,
});
export const stampFolds = (messages: readonly FoldMessage[]) =>
	messages.map((message, index) => ({ ...message, timestamp: index + 1 }));

const file = (name: string, extra: FoldMessage = {}) => ({
	path: `/fixture/${name}`,
	content: `body of ${name}`,
	...extra,
});
const mention = (...files: FoldMessage[]): FoldMessage => ({
	role: "fileMention",
	files,
});
const execution = (extra: FoldMessage = {}): FoldMessage => ({
	role: "bashExecution",
	command: "make",
	output: "built",
	exitCode: 0,
	cancelled: false,
	...extra,
});

/** One message each, of every kind the host turns into a user or developer row. */
export const FOLD_ROWS: Record<string, FoldMessage> = {
	"typed text": foldUser([foldText("do that next")]),
	"typed string": foldUser("do that next"),
	"two texts": foldUser([foldText("first part"), foldText("second part")]),
	"text and image": foldUser([
		foldText("look here"),
		FOLD_IMAGE,
		foldText("closely"),
	]),
	"image alone": foldUser([FOLD_IMAGE]),
	"blank string": foldUser(" \n"),
	"blank text": foldUser([foldText("")]),
	"empty list": foldUser([]),
	"steered text": foldUser([foldText("stop\n\n\nthat  ")], { steering: true }),
	"steered string": foldUser("stop that", { steering: true }),
	"steered image": foldUser([foldText("stop"), FOLD_IMAGE], { steering: true }),
	"hidden credential": foldUser([
		foldText(`use ghp_${"a1B2".repeat(9)} for it`),
	]),
	"lone surrogate": foldUser([foldText("half \ud83d pair")]),
	"developer text": { role: "developer", content: [foldText("mind the gap")] },
	"developer string": { role: "developer", content: "mind the gap" },
	notice: foldCustom("notice", "a job has ended"),
	"notice list": foldCustom("notice", [foldText("a job"), foldText("ended")]),
	"notice with image": foldCustom("notice", [foldText("a job"), FOLD_IMAGE]),
	"blank notice": foldCustom("notice", ""),
	"user notice": foldCustom("notice", "a job has ended", {
		attribution: "user",
	}),
	"excluded notice": foldCustom("notice", "never sent", {
		excludeFromContext: true,
	}),
	hook: { ...foldCustom("notice", "from a hook"), role: "hookMessage" },
	"agent message": foldCustom("irc:incoming", "from a peer"),
	"agent message with image": foldCustom("irc:incoming", [
		foldText("from a peer"),
		FOLD_IMAGE,
	]),
	"guest prompt": foldCustom("collab-prompt", "from a guest", {
		attribution: "user",
	}),
	"side request": foldCustom("btw-inject", "passed on", {
		attribution: "user",
	}),
	skill: foldCustom("skill-prompt", "the skill's body\n", {
		attribution: "user",
	}),
	"blank skill": foldCustom("skill-prompt", "", { attribution: "user" }),
	"steered skill": foldCustom("skill-prompt", "the skill's body\n", {
		attribution: "user",
		details: { steering: true },
	}),
	"rich skill": foldCustom("skill-prompt", "the skill's body\n", {
		attribution: "user",
		details: { argsRichText: ["look at ", { type: "image", n: 1, ref: 1 }] },
	}),
	"voice request": foldCustom("live-delegation", "say it"),
	"voice end": foldCustom("live-ended", "the call is over"),
	"mentioned text file": mention(file("a.md")),
	"mentioned image": mention(file("a.png", { image: FOLD_IMAGE })),
	"mentioned text and image": mention(
		file("a.md"),
		file("a.png", { image: FOLD_IMAGE }),
	),
	"mentioned text and audio": mention(
		file("a.md"),
		file("a.mp3", { audio: FOLD_AUDIO }),
	),
	"mentioned text and video": mention(
		file("a.md"),
		file("a.mp4", { image: FOLD_VIDEO.preview, video: FOLD_VIDEO }),
	),
	"mentioned media of every kind": mention(
		file("a.mp3", { audio: FOLD_AUDIO }),
		file("a.md"),
		file("a.mp4", { image: FOLD_VIDEO.preview, video: FOLD_VIDEO }),
		file("b.md"),
		file("a.png", { image: FOLD_IMAGE }),
	),
	"shell command": execution(),
	"failed shell command": execution({ exitCode: 3 }),
	"shell command with image": execution({ images: [FOLD_IMAGE] }),
	"excluded shell command": execution({ excludeFromContext: true }),
	"python run": {
		role: "pythonExecution",
		code: "print(1)",
		output: "1",
		exitCode: 0,
		cancelled: false,
	},
	"branch summary": { role: "branchSummary", summary: "what the branch did" },
	compaction: { role: "compactionSummary", summary: "what came before" },
	"rich text": foldUser([foldText("see image")], {
		richText: ["see ", { type: "image", n: 1, ref: 1 }, " there"],
	}),
	"steered rich text": foldUser([foldText("see image"), FOLD_IMAGE], {
		richText: ["see ", { type: "image", n: 1, ref: 1 }, " there"],
		steering: true,
	}),
};

const MEDIA_ROWS = [
	"mentioned text and audio",
	"mentioned text and video",
	"mentioned media of every kind",
];

/** The hidden notice a prompt with an attached file has in front of it. */
export const foldAttached = (kind: string, details: FoldMessage): FoldMessage =>
	foldCustom(`${kind}-attachment`, `The user attached ${details.path}`, {
		attribution: "user",
		display: false,
		details,
	});
const RESULT_AUDIO = { ...FOLD_AUDIO, format: { type: "audio/pcm" } };

/** The tail of a long shell command, cut in the middle by the host. */
const CUT_OUTPUT = {
	truncation: {
		direction: "middle",
		truncatedBy: "middle",
		totalLines: 4210,
		totalBytes: 1_048_600,
		outputLines: 201,
		outputBytes: 50_000,
		headRange: { start: 1, end: 100 },
		tailRange: { start: 4111, end: 4210 },
		elidedBytes: 1_048_570,
		elidedLines: 4010,
		artifactId: "7",
	},
};

/**
 * What can follow the response a request continues, beside the single rows
 * above. `result` is the content of the tool result in front; the response is a
 * text answer when there is none.
 */
export const CHAIN_TAILS: Record<
	string,
	{ result?: unknown[]; failed?: true; rows: FoldMessage[] }
> = {
	"failed call": {
		result: [foldText('no "such" file')],
		failed: true,
		rows: [foldUser([foldText("try another")])],
	},
	"tool image behind an empty text": {
		result: [foldText(""), FOLD_IMAGE],
		rows: [],
	},
	"typed audio": {
		rows: [
			foldAttached("audio", { path: "/fixture/talk.mp3" }),
			foldUser([foldText("hear this"), FOLD_AUDIO, foldText("twice")]),
		],
	},
	"audio alone": { rows: [foldUser([FOLD_AUDIO])] },
	"steered audio": {
		result: [foldText("file body")],
		rows: [foldUser([foldText("hear"), FOLD_AUDIO], { steering: true })],
	},
	"rich text with audio": {
		rows: [
			foldUser([foldText("see image"), FOLD_AUDIO, FOLD_IMAGE], {
				richText: ["see ", { type: "image", n: 1, ref: 1 }, " and hear"],
			}),
		],
	},
	"typed video": {
		rows: [
			foldAttached("image", { index: 1, path: "/fixture/a.png" }),
			foldAttached("video", { index: 2, ref: 5, path: "/fixture/clip.mp4" }),
			foldUser([foldText("see these"), FOLD_IMAGE, FOLD_VIDEO.preview]),
		],
	},
	"two typed videos": {
		rows: [
			foldAttached("video", { index: 1, path: "/fixture/one.mp4" }),
			foldAttached("video", {
				index: 2,
				path: "/fixture/two.mp4",
				videoId: "vid_two",
			}),
			foldUser([FOLD_IMAGE, foldText("see these"), FOLD_VIDEO.preview]),
		],
	},
	"video without a preview": {
		rows: [foldUser([{ ...FOLD_VIDEO, preview: undefined }])],
	},
	"audio from a tool": { result: [foldText("heard"), FOLD_AUDIO], rows: [] },
	"audio and video from a tool, then a prompt": {
		result: [FOLD_VIDEO, foldText("got"), RESULT_AUDIO, FOLD_IMAGE],
		rows: [foldUser([foldText("go on")])],
	},
	"mentioned files behind their prompt": {
		rows: [
			foldUser([foldText("read @a.md @a.png")]),
			mention(file("a.png", { image: FOLD_IMAGE }), file("a.md")),
		],
	},
	"mentioned empty file": { rows: [mention(file("a.md", { content: "" }))] },
	"shell commands in front of a prompt": {
		rows: [
			execution({ images: [FOLD_IMAGE] }),
			execution({ command: "ls", output: "", exitCode: undefined }),
			foldUser([foldText("what now?"), FOLD_VIDEO.preview]),
		],
	},
	"cancelled shell command": {
		rows: [execution({ cancelled: true, exitCode: undefined })],
	},
	"long shell command": { rows: [execution({ meta: CUT_OUTPUT })] },
	"shell command cut at its start": {
		rows: [
			execution({
				exitCode: 2,
				meta: {
					truncation: {
						direction: "tail",
						truncatedBy: "bytes",
						totalLines: 900,
						totalBytes: 90_000,
						outputLines: 400,
						outputBytes: 51_200,
						shownRange: { start: 501, end: 900 },
					},
					limits: { columnTruncated: { maxColumn: 768, unit: "bytes" } },
				},
			}),
		],
	},
	"failed Python run": {
		rows: [
			{
				role: "pythonExecution",
				code: "fail()",
				output: "no",
				exitCode: 1,
				cancelled: false,
			},
		],
	},
	"branch summary with odd lines": {
		rows: [
			{
				role: "branchSummary",
				summary: "\n  first  \n\n\n| a |b |\n|--|:-:|\n</x>\n\n",
			},
			foldUser([foldText("go on")]),
		],
	},
	"blank branch summary": { rows: [{ role: "branchSummary", summary: " " }] },
	"todo reminder": {
		result: [foldText("file body")],
		rows: [
			{ role: "developer", content: [foldText("todos are open")] },
			{ role: "developer", content: "still open" },
		],
	},
};

/** Whether `name` needs a host that has audio and video blocks. */
export const holdsMedia = (name: string) => /audio|video|every kind/.test(name);

/** What can stand in front of the message: one result, several, or none at all. */
export const FOLD_FRONTS: Record<
	string,
	(model: FoldModel) => readonly FoldMessage[]
> = {
	"a result": (model) => [
		foldUser([foldText("prompt")]),
		foldAssistant(model, [foldCall("call_1")]),
		foldResult("call_1", [foldText("file body")]),
	],
	"an empty result": (model) => [
		foldUser([foldText("prompt")]),
		foldAssistant(model, [foldCall("call_1")]),
		foldResult("call_1", []),
	],
	"a failed result": (model) => [
		foldUser([foldText("prompt")]),
		foldAssistant(model, [foldCall("call_1")]),
		foldResult("call_1", [foldText("no such file")], { isError: true }),
	],
	"a result with an image": (model) => [
		foldUser([foldText("prompt")]),
		foldAssistant(model, [foldCall("call_1")]),
		foldResult("call_1", [foldText("a picture"), RESULT_IMAGE]),
	],
	"three results": (model) => [
		foldUser([foldText("prompt")]),
		foldAssistant(model, [
			foldText("three at once"),
			foldCall("call_1"),
			foldCall("call_2"),
			foldCall("call_3"),
		]),
		foldResult("call_1", [foldText("one")]),
		foldResult("call_2", [foldText("two"), RESULT_IMAGE]),
		foldResult("call_3", [foldText("three")]),
	],
	"a call without a result": (model) => [
		foldUser([foldText("prompt")]),
		foldAssistant(model, [foldCall("call_1")]),
	],
	"an aborted call": (model) => [
		foldUser([foldText("prompt")]),
		foldAssistant(model, [foldText("wait"), foldCall("call_1")], {
			stopReason: "aborted",
		}),
	],
	"a stale result": (model) => [
		foldUser([foldText("prompt")]),
		foldAssistant(model, [foldCall("call_1")]),
		foldResult("call_1", [foldText("file body")]),
		foldResult("call_gone", [foldText("nobody asked")]),
	],
	"an answer": (model) => [
		foldUser([foldText("prompt")]),
		foldAssistant(model, [foldText("done")]),
	],
	nothing: () => [foldUser([foldText("prompt")])],
};

/** Every row behind every front, and rows behind one another. */
export function* foldHistories(
	model: FoldModel,
	version: string,
): Generator<[string, FoldMessage[]]> {
	const before = (major: number, minor: number, patch = 0) => {
		const [a, b, c] = version.split(".").map(Number);
		return (a - major || b - minor || c - patch) < 0;
	};
	const names = Object.keys(FOLD_ROWS).filter(
		// These blocks do not exist on the older hosts.
		(name) => !MEDIA_ROWS.includes(name) || !before(19, 6),
	);
	const rest = [
		foldAssistant(model, [foldText("answer")]),
		foldUser([foldText("later")]),
	];
	for (const [front, history] of Object.entries(FOLD_FRONTS))
		for (const [index, name] of names.entries()) {
			const next = names[(index + 7) % names.length];
			const last = names[(index + 19) % names.length];
			for (const rows of [[name], [name, next], [name, next, last]]) {
				const label = `${rows.join(" + ")} behind ${front}`;
				const messages = [
					...history(model),
					...rows.map((row) => FOLD_ROWS[row]),
				];
				yield [`${label}, at the end`, stampFolds(messages)];
				yield [label, stampFolds([...messages, ...rest])];
			}
		}
	yield [
		"messages behind every step of a long turn",
		stampFolds([
			foldUser([foldText("prompt")]),
			...[1, 2, 3, 4].flatMap((step) => [
				foldAssistant(model, [foldCall(`call_${step}`)]),
				foldResult(`call_${step}`, [foldText(`step ${step}`)]),
				foldUser([foldText(`note ${step}`)], { steering: step % 2 === 0 }),
			]),
		]),
	];
}

/** Shell commands with images beside every other place an image can stand. */
export function* shellImageHistories(
	model: FoldModel,
): Generator<[string, FoldMessage[]]> {
	const shell = (...data: string[]) =>
		execution({ images: data.map((data) => ({ ...FOLD_IMAGE, data })) });
	const prompt = foldUser([foldText("prompt")]);
	const shown = foldUser([foldText("look here"), FOLD_IMAGE]);
	const answer = foldAssistant(model, [foldText("done")]);
	const call = [
		foldAssistant(model, [foldCall("call_1")]),
		foldResult("call_1", [foldText("a picture"), RESULT_IMAGE]),
	];
	const cases: Record<string, FoldMessage[]> = {
		"no other image": [prompt, answer, shell("U0hFTEw="), foldUser("next")],
		"an image in front": [shown, answer, shell("U0hFTEw="), foldUser("next")],
		"an image behind": [prompt, answer, shell("U0hFTEw="), shown],
		"the same image twice": [shown, answer, shell(FOLD_IMAGE.data)],
		"two images of one command": [shown, answer, shell("T05F", "VFdP")],
		"two commands": [shown, answer, shell("T05F"), shell("VFdP")],
		"an image from a tool": [prompt, ...call, shell("U0hFTEw="), answer],
		"a command without images": [shown, answer, shell(), foldUser("next")],
		"an excluded command": [
			shown,
			answer,
			{ ...shell("U0hFTEw="), excludeFromContext: true },
			foldUser("next"),
		],
	};
	for (const [name, messages] of Object.entries(cases))
		yield [name, stampFolds(messages)];
}

/** Images that tools returned, for models that may not take them in the result. */
export function* toolImageHistories(
	model: FoldModel,
): Generator<[string, FoldMessage[]]> {
	const image = (data: string, extra: FoldMessage = {}) => ({
		...FOLD_IMAGE,
		data,
		...extra,
	});
	const step = (from: number, ...contents: unknown[][]): FoldMessage[] => [
		foldAssistant(
			model,
			contents.map((_, index) => foldCall(`call_${from + index}`)),
		),
		...contents.map((content, index) =>
			foldResult(`call_${from + index}`, content),
		),
	];
	const prompt = foldUser([foldText("prompt")]);
	const answer = foldAssistant(model, [foldText("done")]);
	const next = foldUser([foldText("next")]);
	const picture = [foldText("a picture"), image("T05F")];
	const [call, ...results] = step(1, picture, [image("VFdP")]);
	const cases: Record<string, FoldMessage[]> = {
		"at the end": [prompt, ...step(1, picture)],
		"in front of an answer": [prompt, ...step(1, picture), answer, next],
		"in front of a prompt": [prompt, ...step(1, picture), next, answer],
		"without a text": [prompt, ...step(1, [image("T05F")]), answer],
		"between texts": [
			prompt,
			...step(1, [foldText("a"), image("T05F"), foldText("b"), image("VFdP")]),
			next,
		],
		"in a failed result": [
			prompt,
			call,
			{ ...results[0], isError: true },
			results[1],
			next,
		],
		"in several results of a row": [
			prompt,
			...step(1, picture, [foldText("only text")], [image("VFdP")]),
			answer,
		],
		"in results out of the calls' order": [
			prompt,
			call,
			results[1],
			results[0],
			next,
		],
		"in every step": [prompt, ...step(1, picture), ...step(2, picture), next],
		"beside images of prompts": [
			foldUser([foldText("look"), image("VVNFUg==")]),
			...step(1, picture),
			foldUser([image("VVNFUg=="), foldText("again")]),
		],
		"as an address": [
			prompt,
			...step(1, [image("", { url: "https://example.test/a.png" })]),
			answer,
		],
		"as a file of the provider": [
			prompt,
			...step(1, [
				image("T05F", {
					providerFile: { provider: "google", uri: "https://files.test/1" },
				}),
			]),
			answer,
		],
		// Code the agent runs with the host's eval tool can return an image with a
		// file reference of any provider.
		"as a file of another provider": [
			prompt,
			...step(1, [
				image("T05F", {
					providerFile: {
						provider: "openai",
						id: "file_1",
						uri: "https://files.test/1",
					},
				}),
			]),
			answer,
		],
		"without a result": [prompt, call, results[0], next],
	};
	for (const [name, messages] of Object.entries(cases))
		yield [name, stampFolds(messages)];
}
