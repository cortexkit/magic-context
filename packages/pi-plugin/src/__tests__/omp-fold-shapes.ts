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
				// The plan does not count a shell command's images outside a tool
				// result, so a second image in the history would be one too many.
				if (rows.length > 1 && rows.includes("shell command with image"))
					continue;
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
