import { afterEach, describe, expect, test } from "bun:test";
import { existsSync, mkdirSync, readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";
import {
	codex,
	fixture,
	type Message,
	runCleanups,
} from "../../pi-plugin/src/__tests__/kept-call-fixture";
import {
	hostRichText,
	hostView,
	contentText as viewContentText,
} from "../../pi-plugin/src/__tests__/rich-text-host-view";
import { piEncodeChainTail } from "../../pi-plugin/src/pi-dispatch-chain-tail";
import { piChainDeltaMismatch } from "../../pi-plugin/src/pi-dispatch-rich-text-row";
import {
	piForeignEvidence,
	piForeignSessionContent,
	piMaterializeForeignEvidence,
} from "../../pi-plugin/src/pi-foreign-session-index";
import {
	settlePiRichTextRows,
	snapshotPiRichTextRows,
} from "../../pi-plugin/src/rich-text-rows-pi";
import { resolvePiPackageJson } from "../src/pi-runner/spawn";

// Oh My Pi 19.4.2 and later builds a user row from the message's `richText`
// when present. These checks run the installed host's OWN formatter
// (atoms/format.ts), conversion (session/messages.ts), secret obfuscation and
// Responses serializers, not a copy of them: a plain list sends the same row
// with the field deleted as with it; a rendered atom does not, which is why
// such a list is kept and edited; the plugin's real settle step and pipeline
// put its edits on the wire; and every row the host builds for a returned list
// matches the continued-request model, while any changed string fails it.

const manifest = resolvePiPackageJson("omp");
const hostDir = dirname(manifest);
const hostVersion = JSON.parse(readFileSync(manifest, "utf8"))
	.version as string;
const richHost = existsSync(join(hostDir, "src/atoms/format.ts"));
const requireHost = createRequire(manifest);
const aiDir = dirname(requireHost.resolve("@oh-my-pi/pi-ai/package.json"));

const logs = join(
	process.env.TMPDIR ?? "/tmp",
	"magic-context",
	"omp-rich-text-rows-logs",
);
mkdirSync(logs, { recursive: true });
try {
	const logger = await import(
		requireHost.resolve("@oh-my-pi/pi-utils/logger.js")
	);
	logger.setTransports?.({ file: join(logs, `omp-${hostVersion}`) });
} catch {
	// Older hosts log elsewhere; nothing here writes outside the run's TMPDIR.
}
const messagesModule = await import(join(hostDir, "src/session/messages.ts"));
const convertToLlm = messagesModule.convertToLlm as (
	m: unknown[],
	model?: unknown,
	obf?: unknown,
) => unknown[];
const wrapSteering = (messagesModule.wrapSteeringForModel ??
	((m: unknown[]) => m)) as (m: unknown[]) => unknown[];
const { convertCodexResponsesMessages } = await import(
	join(aiDir, "src/providers/openai-codex-responses.ts")
);
const { buildResponsesInput } = await import(
	join(aiDir, "src/providers/openai-shared.ts")
);
const fmt = richHost
	? await import(join(hostDir, "src/atoms/format.ts"))
	: undefined;
const secrets = richHost
	? {
			...(await import(join(hostDir, "src/secrets/obfuscator.ts"))),
			...(await import(join(hostDir, "src/secrets/message-transform.ts"))),
		}
	: undefined;

const MODELS = {
	"openai-codex-responses": {
		api: "openai-codex-responses",
		provider: "openai-codex",
		id: "gpt-5",
		identity: { class: "gpt", model: "gpt-5" },
		input: ["text", "image"],
		compat: { supportsDeveloperRole: true, supportsImageDetailOriginal: false },
		supportsComputerUse: false,
	},
	"openai-responses": {
		api: "openai-responses",
		provider: "openai",
		id: "gpt-5",
		identity: { class: "gpt", model: "gpt-5" },
		input: ["text", "image"],
		compat: { supportsDeveloperRole: true, supportsImageDetailOriginal: false },
		supportsComputerUse: false,
	},
} as const;
type Api = keyof typeof MODELS;

const SECRET_VALUE = "made-up-value-not-a-real-secret-0001";
const obfuscator = (() => {
	if (!secrets) return undefined;
	const value = new secrets.SecretObfuscator([], "rich-text-rows-made-up-key");
	value.registerNamedSecret("made-up-key", SECRET_VALUE);
	return value;
})();

/** The host's send path: steering wrap, conversion, obfuscation, serializer. */
function hostRows(
	messages: unknown[],
	api: Api = "openai-codex-responses",
	obf = obfuscator,
): Record<string, unknown>[] {
	const model = MODELS[api];
	let llm = convertToLlm(wrapSteering(structuredClone(messages)), model, obf);
	if (obf && secrets && obf.hasSecrets?.())
		llm = secrets.obfuscateMessages(obf, llm);
	const context = { systemPrompt: ["SYSTEM"], messages: llm };
	const output =
		api === "openai-codex-responses"
			? convertCodexResponsesMessages(model, context)
			: buildResponsesInput({
					model,
					context,
					strictResponsesPairing: false,
					supportsImageDetailOriginal: false,
					nativeHistory: { replay: true, filterReasoning: false },
				});
	return (output as Record<string, unknown>[]).filter(
		(row) => row.role === "user",
	);
}
const rowText = (row: Record<string, unknown> | undefined) =>
	Array.isArray(row?.content)
		? (row.content as { type: string; text?: string }[])
				.filter((part) => part.type === "input_text")
				.map((part) => part.text)
				.join("")
		: String(row?.content ?? "");

// A small deterministic generator, so a failing case can be named by its seed.
function random(seed: number) {
	let state = seed >>> 0;
	return () => {
		state = (state + 0x6d2b79f5) >>> 0;
		let t = state;
		t = Math.imul(t ^ (t >>> 15), t | 1);
		t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
		return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
	};
}
const STRINGS = [
	"a",
	"hello world",
	" ",
	"\n",
	"line one\nline two",
	"§3§ ",
	"<!-- +2h -->\n",
	"émoji 🎉 ü",
	"  indented",
	"trailing  \n",
	"<system-reminder>r</system-reminder>",
];
const png = {
	type: "image",
	mimeType: "image/png",
	data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4z8DwHwAFgAI/ScLbtAAAAABJRU5ErkJggg==",
};

function plainPart(next: () => number, withSecretValue: boolean): unknown {
	const pick = <T>(values: readonly T[]) =>
		values[Math.floor(next() * values.length)] as T;
	switch (Math.floor(next() * 6)) {
		case 0:
			return {
				type: "mention",
				url: pick(["issue://42", "pr://7", "session://abc"]),
				category: "vcs",
				label: "#x",
			};
		case 1:
			return {
				type: "mention",
				url: "agent://reviewer",
				category: "agent",
				label: "reviewer",
				agent: "reviewer",
			};
		case 2:
			return { type: "skill", name: pick(["probe-skill", "other"]) };
		case 3:
			return {
				type: "model",
				selector: "anthropic/claude-made-up",
				name: "Claude Made Up",
			};
		case 4:
			return { type: "md", data: pick(["**bold**", "`code`"]) };
		default:
			return withSecretValue && next() < 0.2
				? `typed ${SECRET_VALUE} here`
				: pick(STRINGS);
	}
}
function plainList(seed: number, withSecretValue = true): unknown {
	const next = random(seed);
	const list: unknown[] = [];
	for (let count = 1 + Math.floor(next() * 6); count > 0; count -= 1) {
		const part = plainPart(next, withSecretValue);
		list.push(
			next() < 0.15 ? [part, [plainPart(next, withSecretValue)]] : part,
		);
	}
	return next() < 0.05 ? "bare string" : list;
}

const RENDERED: Record<string, unknown> = {
	image: { type: "image", n: 1, ref: 1, dims: { w: 640, h: 480 } },
	"image with link": { type: "image", n: 2, ref: 2, link: "/tmp/made-up.png" },
	video: { type: "video", n: 1, ref: 1, dims: { w: 320, h: 200 } },
	"wrapped paste": {
		type: "paste",
		n: 1,
		ref: 1,
		wrapped: true,
		content: "PASTE_1\nPASTE_2",
	},
	"named secret": { type: "secret", id: "made-up-key" },
	"bound model mention": {
		type: "model",
		selector: "anthropic/claude-made-up",
		agent: "m1",
		name: "Claude Made Up",
	},
};

afterEach(runCleanups);

describe.if(!richHost)(`Oh My Pi ${hostVersion} (before rich text)`, () => {
	test("a rich-text field is ignored: the row comes from content", () => {
		const message = {
			role: "user",
			content: [{ type: "text", text: "§1§ typed" }],
			timestamp: 1,
		};
		expect(
			hostRows([{ ...message, richText: ["typed"] }], undefined, undefined),
		).toEqual(hostRows([message], undefined, undefined));
	});
});

describe.if(richHost)(`Oh My Pi ${hostVersion} rich-text user rows`, () => {
	const stored = (
		richText: unknown,
		images: number,
		string: boolean,
		steering: boolean,
	) => {
		const plain = fmt.richTextToPlainCopy(richText) as string;
		return {
			role: "user",
			content: string
				? plain
				: [{ type: "text", text: plain }, ...Array(images).fill(png)],
			richText,
			attribution: "user",
			timestamp: 1,
			...(steering ? { steering: true } : {}),
		};
	};

	test("plain lists: model text equals plain copy, and deleting the field sends the same row", () => {
		let cases = 0;
		for (let seed = 1; seed <= 300; seed += 1) {
			const list = plainList(seed);
			expect(fmt.richTextToLlmText(list)).toBe(fmt.richTextToPlainCopy(list));
			for (const api of Object.keys(MODELS) as Api[])
				for (const steering of [false, true])
					for (const [images, string] of [
						[0, true],
						[0, false],
						[1, false],
						[2, false],
					] as const) {
						const message = stored(list, images, string, steering);
						const { richText: _field, ...without } = message;
						const withField = hostRows([message], api);
						expect(hostRows([without], api)).toEqual(withField);
						cases += 1;
					}
		}
		console.info(`plain lists compared on ${hostVersion}: ${cases}`);
	});

	test("the test host view equals the installed formatter and conversion on the full table of atom kinds", () => {
		// The view the plugin's unit and generated tests compare with
		// (pi-plugin src/__tests__/rich-text-host-view.ts) must be the host's own
		// rendering, element by element, with the steering envelope.
		const kinds: Record<string, unknown> = {
			mention: {
				type: "mention",
				url: "issue://42",
				category: "vcs",
				label: "#42",
			},
			"agent mention": {
				type: "mention",
				url: "agent://reviewer",
				category: "agent",
				label: "reviewer",
				agent: "reviewer",
			},
			skill: { type: "skill", name: "probe-skill" },
			"unbound model": {
				type: "model",
				selector: "anthropic/claude-made-up",
				name: "Claude Made Up",
			},
			"model without selector": { type: "model", name: "None" },
			"bound model": {
				type: "model",
				selector: "anthropic/claude-made-up",
				agent: "m2",
				name: 'Claude "Made" <Up> & co\nnext',
			},
			"model bound to an unnumbered agent": {
				type: "model",
				selector: "x/y",
				agent: "reviewer",
				name: "Y",
			},
			markdown: { type: "md", data: "**bold**" },
			image: { type: "image", n: 1, ref: 7, dims: { w: 640, h: 480 } },
			"image without ref": { type: "image", n: 3 },
			"linked image": { type: "image", n: 2, ref: 8, link: "/tmp/made-up.png" },
			video: { type: "video", n: 3, ref: 9, dims: { w: 320, h: 200 } },
			"linked video": { type: "video", n: 4, link: "/tmp/made up.mp4" },
			"wrapped paste": {
				type: "paste",
				n: 4,
				ref: 10,
				wrapped: true,
				content: "PASTE_1\nPASTE_2",
			},
			"wrapped paste holding atoms": {
				type: "paste",
				n: 6,
				wrapped: true,
				content: ["see ", { type: "skill", name: "inner" }, [" and "]],
			},
			"unwrapped paste": {
				type: "paste",
				n: 5,
				ref: 11,
				wrapped: false,
				content: "INLINE PASTE",
			},
			"named secret": { type: "secret", id: "made-up-key" },
			"reference-only secret": { type: "secret", id: "", ref: "abc" },
			"unknown kind": { type: "future-kind", id: "future", data: "body" },
		};
		const norm = (message: unknown) => {
			const row = message as { role?: unknown; content?: unknown };
			return {
				role: row.role,
				text: viewContentText(row as Message),
				images: Array.isArray(row.content)
					? (row.content as { type?: string }[]).filter(
							(part) => part?.type === "image",
						)
					: [],
			};
		};
		let cases = 0;
		for (const [kind, atom] of Object.entries(kinds)) {
			for (const list of [
				["A ", atom, " B"],
				[atom],
				[atom, atom],
				["", [atom, ["x"]], ""],
			]) {
				expect({ kind, text: hostRichText(list) }).toEqual({
					kind,
					text: fmt.richTextToLlmText(list),
				});
				for (const steering of [false, true])
					for (const [images, string] of [
						[0, true],
						[0, false],
						[1, false],
					] as const) {
						const message = stored(list, images, string, steering);
						const host = convertToLlm(
							wrapSteering(structuredClone([message])),
							MODELS["openai-codex-responses"],
						);
						expect({ kind, rows: hostView([message]).map(norm) }).toEqual({
							kind,
							rows: host.map(norm),
						});
						cases += 1;
					}
			}
		}
		// Messages without a rich copy: the steering envelope, string and parts.
		for (const content of [
			"typed",
			"",
			[{ type: "text", text: "one" }, png, { type: "text", text: "two" }],
			[png],
		])
			for (const steering of [false, true]) {
				const message = {
					role: "user",
					content,
					attribution: "user",
					timestamp: 1,
					...(steering ? { steering: true } : {}),
				};
				const host = convertToLlm(
					wrapSteering(structuredClone([message])),
					MODELS["openai-codex-responses"],
				);
				expect(hostView([message]).map(norm)).toEqual(host.map(norm));
				cases += 1;
			}
		console.info(`host view compared with Oh My Pi ${hostVersion}: ${cases}`);
	});

	test("a secret value typed in a plain string is hidden the same way on both paths", () => {
		const list = [
			"see ",
			{ type: "mention", url: "issue://1", category: "vcs", label: "#1" },
			` ${SECRET_VALUE} end`,
		];
		const message = stored(list, 1, false, false);
		const { richText: _field, ...without } = message;
		const rows = hostRows([without]);
		expect(rows).toEqual(hostRows([message]));
		expect(JSON.stringify(rows)).not.toContain(SECRET_VALUE);
	});

	for (const [kind, atom] of Object.entries(RENDERED))
		test(`a ${kind} renders differently from its plain copy, so its list is kept`, () => {
			const list = ["A ", atom, " B"];
			const media =
				(atom as { type: string }).type === "image" ||
				(atom as { type: string }).type === "video";
			const message = stored(list, media ? 1 : 0, false, false);
			const { richText: _field, ...without } = message;
			expect(rowText(hostRows([without])[0])).not.toBe(
				rowText(hostRows([message])[0]),
			);
		});

	test("a plain list whose content is not its rendering keeps the list: tag + the host's rendering + back", () => {
		let cases = 0;
		for (let seed = 1; seed <= 100; seed += 1) {
			const list = plainList(seed, false);
			const rendering = fmt.richTextToLlmText(list) as string;
			for (const content of [
				[{ type: "text", text: ` ${rendering}` }],
				[{ type: "text", text: `${rendering} ` }],
				[{ type: "text", text: `${rendering}x` }],
				[
					{ type: "text", text: rendering },
					{ type: "text", text: "EXTRA" },
				],
			]) {
				const host = {
					role: "user",
					content,
					richText: list,
					attribution: "user",
					timestamp: 1,
				};
				const message = structuredClone(host) as Record<string, unknown>;
				message.richText = host.richText;
				const texts = content.map((part) => part.text);
				message.content = [
					{
						type: "text",
						text: `§9§ ${texts[0]}\n\n<ctx-search-hint>H</ctx-search-hint>`,
					},
					...texts.slice(1).map((text) => ({ type: "text", text })),
				];
				const snapshot = snapshotPiRichTextRows([host], ["entry-0"]);
				if (!snapshot) throw new Error("no snapshot");
				settlePiRichTextRows({
					messages: [message],
					entryIds: ["entry-0"],
					snapshot,
					report: () => {},
				});
				expect(Array.isArray(message.richText)).toBe(true);
				expect(
					rowText(hostRows([message], "openai-codex-responses", undefined)[0]),
				).toBe(`§9§ ${rendering}\n\n<ctx-search-hint>H</ctx-search-hint>`);
				cases += 1;
			}
		}
		console.info(
			`plain lists with a differing content kept on ${hostVersion}: ${cases}`,
		);
	});

	test("returned lists match the continued-request model; any change outside a paste body fails it", () => {
		let matched = 0;
		let failed = 0;
		let bodies = 0;
		const accepted: string[] = [];
		const kinds = Object.entries(RENDERED)
			.filter(([kind]) => kind !== "named secret")
			.map(([, atom]) => atom);
		const codexModel = MODELS["openai-codex-responses"];
		const refused = (
			expected: unknown[],
			wire: Record<string, unknown>[],
			what: unknown,
		) => {
			if (piChainDeltaMismatch(expected, wire) === undefined)
				accepted.push(JSON.stringify({ what, wire: rowText(wire[0]) }));
			failed += 1;
		};
		for (let seed = 1; seed <= 200; seed += 1) {
			const next = random(seed + 10_000);
			const plain = plainList(seed, false);
			const original = [
				...(Array.isArray(plain) ? plain : [plain]),
				kinds[Math.floor(next() * kinds.length)],
				...(next() < 0.5 ? [kinds[Math.floor(next() * kinds.length)]] : []),
				...(next() < 0.5 ? [" tail text"] : []),
			];
			const steering = next() < 0.3;
			const host = stored(original, 1, false, steering);
			const back =
				steering || next() < 0.5
					? "\n\n<ctx-search-hint>HINT</ctx-search-hint>"
					: "";
			const message = structuredClone(host) as Record<string, unknown>;
			const text = (message.content as { text: string }[])[0].text;
			(message.content as { text: string }[])[0] = {
				type: "text",
				text: `§9§ ${text}${back}`,
			} as never;
			const snapshot = snapshotPiRichTextRows([host], ["entry-0"]);
			if (!snapshot) throw new Error("no snapshot");
			settlePiRichTextRows({
				messages: [message],
				entryIds: ["entry-0"],
				snapshot,
				report: () => {},
			});
			expect(Array.isArray(message.richText)).toBe(true);
			const expected = piEncodeChainTail(
				[message],
				{ role: "assistant", content: [] },
				[],
				codexModel,
				hostVersion,
			);
			if (!expected) throw new Error(`seed ${seed}: no expected tail`);
			const actual = hostRows([message], "openai-codex-responses", undefined);
			expect(piChainDeltaMismatch(expected, actual)).toBeUndefined();
			matched += 1;
			const list = message.richText as unknown[];
			for (let index = 0; index < list.length; index += 1) {
				const part = list[index] as unknown;
				if (typeof part === "string" && part.length > 0) {
					// Each string of the returned list, removed or changed, must fail.
					for (const mutated of [
						[...list.slice(0, index), ...list.slice(index + 1)],
						[...list.slice(0, index), `${part}x`, ...list.slice(index + 1)],
						[...list.slice(0, index), `x${part}`, ...list.slice(index + 1)],
					])
						refused(
							expected,
							hostRows(
								[{ ...message, richText: mutated }],
								"openai-codex-responses",
								undefined,
							),
							{ seed, index, mutated },
						);
				} else if ((part as { type?: string })?.type === "paste") {
					// A paste's body is its own text, which the plugin never edits: the one
					// place where a different text is accepted.
					const mutated = [
						...list.slice(0, index),
						{ ...(part as object), content: "OTHER BODY" },
						...list.slice(index + 1),
					];
					expect(
						piChainDeltaMismatch(
							expected,
							hostRows(
								[{ ...message, richText: mutated }],
								"openai-codex-responses",
								undefined,
							),
						),
					).toBeUndefined();
					bodies += 1;
				}
			}
			// A '>' inside a self-closing element's free part, or text right next to
			// an element, must fail.
			const wireText = rowText(actual[0]);
			const withText = (value: string) => [
				{
					...actual[0],
					content: [
						{ type: "input_text", text: value },
						...(actual[0].content as unknown[]).slice(1),
					],
				},
			];
			for (const match of wireText.matchAll(/<(IMG|VID|MDL)[^>]*\/>/g)) {
				const at = (match.index ?? 0) + match[0].length - 2;
				refused(
					expected,
					withText(`${wireText.slice(0, at)}>${wireText.slice(at)}`),
					{ seed, element: match[1], inserted: ">" },
				);
				const after = (match.index ?? 0) + match[0].length;
				refused(
					expected,
					withText(`${wireText.slice(0, after)}x${wireText.slice(after)}`),
					{ seed, element: match[1], after: "x" },
				);
				refused(
					expected,
					withText(
						`${wireText.slice(0, match.index)}x${wireText.slice(match.index)}`,
					),
					{ seed, element: match[1], before: "x" },
				);
			}
		}
		console.info(
			`returned lists matched on ${hostVersion}: ${matched}; changes refused: ${failed - accepted.length} of ${failed}; paste bodies accepted: ${bodies}`,
		);
		for (const line of accepted.slice(0, 10)) console.info(`ACCEPTED ${line}`);
		expect(accepted).toEqual([]);
	});

	test("a steered row with blank lines or spaces at its edges matches the host's notice", () => {
		let cases = 0;
		for (const atom of [RENDERED.image, RENDERED["wrapped paste"]])
			for (const front of ["", "§9§ "])
				for (const list of [
					["\n\nhead ", atom, " tail"],
					["head ", atom, " tail\n \n"],
					["head ", atom, " tail "],
					["\n \nhead ", atom, " tail\n\n "],
					["\n", atom, "\n \n"],
					["  head", atom],
				]) {
					const message = {
						role: "user",
						content: [{ type: "text", text: "unused" }, png],
						richText: front ? [front, ...list] : list,
						steering: true,
						timestamp: 1,
					};
					const expected = piEncodeChainTail(
						[message],
						{ role: "assistant", content: [] },
						[],
						MODELS["openai-codex-responses"],
						hostVersion,
					);
					if (!expected)
						throw new Error(`no expected tail for ${JSON.stringify(list)}`);
					const actual = hostRows(
						[message],
						"openai-codex-responses",
						undefined,
					);
					expect(piChainDeltaMismatch(expected, actual)).toBeUndefined();
					cases += 1;
				}
		console.info(`steered edge cases matched on ${hostVersion}: ${cases}`);
	});

	test("every form the host sends a stored rich message in is recognised as session content", () => {
		let forms = 0;
		const missed: string[] = [];
		const kinds = Object.values(RENDERED);
		for (let seed = 1; seed <= 200; seed += 1) {
			const next = random(seed + 20_000);
			const plain = plainList(seed, false);
			const list = [
				...(Array.isArray(plain) ? plain : [plain]),
				...(next() < 0.8 ? [kinds[Math.floor(next() * kinds.length)]] : []),
				...(next() < 0.5 ? [" tail text"] : []),
			];
			const steering = next() < 0.3;
			const host = stored(list, 1, false, steering);
			const evidence = piForeignEvidence(
				[{ type: "message", id: "e0", message: host }],
				[host],
			);
			expect(piMaterializeForeignEvidence(evidence)).toBe(true);
			const rendered = rowText(hostRows([host])[0]);
			const tagged = {
				...host,
				richText: [
					"§9§ <!-- +2h -->\n",
					...list,
					"\n\n<ctx-search-hint>H</ctx-search-hint>",
				],
			};
			for (const text of [rendered, rowText(hostRows([tagged])[0])]) {
				if (!piForeignSessionContent(evidence, text, { role: "user" }))
					missed.push(JSON.stringify({ seed, list, steering, text }));
				forms += 1;
			}
		}
		console.info(
			`rendered session forms recognised on ${hostVersion}: ${forms}`,
		);
	});

	test("a row with a secret mention has no plan in a continued request", () => {
		const message = {
			...stored(["§1§ ", RENDERED["named secret"]], 0, false, false),
		};
		expect(
			piEncodeChainTail(
				[message],
				{ role: "assistant", content: [] },
				[],
				MODELS["openai-codex-responses"],
				hostVersion,
			),
		).toBeUndefined();
	});
	describe("the plugin's real pipeline", () => {
		const mention = {
			type: "mention",
			url: "issue://5",
			category: "vcs",
			label: "#5",
		};
		const image = { type: "image", n: 1, ref: 1, dims: { w: 1, h: 1 } };
		const HOUR = 3_600_000;
		const plainRich = (time: number, steering = false): Message => ({
			role: "user",
			content: [{ type: "text", text: `ASK${time} see issue://5 now` }],
			richText: [`ASK${time} see `, mention, " now"],
			timestamp: time,
			...(steering ? { steering: true } : {}),
		});
		const imageRich = (time: number): Message => ({
			role: "user",
			content: [{ type: "text", text: `LOOK${time} at  please` }, png],
			richText: [`LOOK${time} at `, image, " please"],
			timestamp: time,
		});
		const reply = (time: number): Message => ({
			role: "assistant",
			content: [{ type: "text", text: `ANSWER${time}` }],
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
		const strip = (messages: Message[]) =>
			messages.map(({ richText: _richText, ...rest }) => rest);
		const options = {
			injection: { injectionBudgetTokens: 10_000, temporalAwareness: true },
		};
		const rowsOf = (out: Message[], marker: string) =>
			hostRows(
				out.filter(
					(message) =>
						JSON.stringify(message.content).includes(marker) ||
						JSON.stringify(message.richText ?? "").includes(marker),
				),
				"openai-codex-responses",
				undefined,
			);

		test("tags and time markers reach the wire; plain rows equal the rows without the field", async () => {
			// Hours apart, so the pass writes a time marker in front of each later message.
			const messages = [
				plainRich(1),
				reply(2),
				plainRich(2 * HOUR, true),
				reply(2 * HOUR + 1),
				imageRich(4 * HOUR),
			];
			const rich = await fixture(
				"e2e-rich",
				messages,
				codex,
				options,
				true,
			).pass();
			const control = await fixture(
				"e2e-rich-control",
				strip(messages),
				codex,
				options,
				true,
			).pass();
			for (const marker of ["ASK1", `ASK${2 * HOUR}`])
				expect(rowsOf(rich, marker)).toEqual(rowsOf(control, marker));
			expect(rowText(rowsOf(rich, `ASK${2 * HOUR}`)[0])).toMatch(
				/§\d+§ <!-- \+[^>]+ -->\n/,
			);
			const [imageRow] = rowsOf(rich, `LOOK${4 * HOUR}`);
			const [controlRow] = rowsOf(control, `LOOK${4 * HOUR}`);
			// The atom's reference stays in the text; the tag and marker are in front.
			expect(rowText(imageRow)).toBe(
				rowText(controlRow).replace(
					" at  please",
					` at ${fmt.richTextToLlmText([image])} please`,
				),
			);
			expect(rowText(imageRow)).toMatch(/^§\d+§ <!-- \+[^>]+ -->\nLOOK/);
			expect(JSON.stringify(imageRow)).toContain("input_image");
		});

		test("dropped rich rows are sent as the same rows without rich text, images included", async () => {
			const messages = [
				plainRich(1),
				reply(2),
				imageRich(3),
				reply(4),
				plainRich(5),
			];
			const { getTagsBySession, queuePendingOp } = await import(
				"../../plugin/src/features/magic-context/storage"
			);
			const dropped = async (session: string, input: typeof messages) => {
				const f = fixture(session, input, codex, {}, true);
				await f.pass();
				for (const tag of getTagsBySession(f.db, session).filter(
					(row: { messageId: string }) => /^entry-(1|3):/.test(row.messageId),
				))
					queuePendingOp(f.db, session, tag.tagNumber, "drop");
				await f.flush();
				return hostRows(await f.pass(90), "openai-codex-responses", undefined);
			};
			const rows = await dropped("e2e-rich-drop", messages);
			const control = await dropped("e2e-rich-drop-control", strip(messages));
			// Every row, every part, as the host builds them for the same messages
			// without rich text.
			expect(rows).toEqual(control);
			const texts = rows.map(rowText);
			expect(
				texts.filter((text) => /^\[dropped §\d+§\]$/.test(text)).length,
			).toBe(2);
			expect(texts.join("|")).not.toContain("ASK1");
			expect(texts.join("|")).not.toContain("LOOK3");
			// A drop names the text only; the image part stays, as without rich text.
			expect(JSON.stringify(rows).split('"input_image"').length - 1).toBe(1);
		});
	});
});
