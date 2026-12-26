import { describe, expect, spyOn, test } from "bun:test";
import { lkgContentFields } from "@magic-context/core/hooks/magic-context/lkg-slot";
import { piNativeDropWireDifference } from "./native-replay-pi";
import { PI_OMP_GLYPH_NOTICE, piEncodeGlyphText } from "./pi-dispatch-glyph";
import { piDispatchHarm } from "./pi-dispatch-harm";
import { piHarmCapturePrepared } from "./pi-dispatch-harm-text";
import * as windows from "./pi-dispatch-harm-windows";

const user = (content: string) => ({ role: "user", content });
const modelReply = (content: string) => ({ role: "assistant", content });
const result = (content: string) => ({
	role: "toolResult",
	content,
	toolCallId: "call_1",
});
const m0 = `<session-history>${"The deployment was tested on a separate machine. ".repeat(12)}\ue0a0</session-history>`;
const m1 =
	"<session-history-since>Verified the rollback had no effect on saved data.</session-history-since>";
const prompt = "The user's next question";
const prepared = [user(m0), user(m1), result("[dropped §5§]"), user(prompt)];

function snapshots(messages: unknown[]) {
	return messages.map((message, index) => {
		const fields = lkgContentFields(message);
		if (!fields) throw new Error("test message must be representable");
		return { id: String(index), fields };
	});
}

function generate(seed: number) {
	return (bound: number) => {
		seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
		return (seed >>> 8) % bound;
	};
}
function sample(length: number, draw = generate(60)) {
	return Array.from({ length }, () => String.fromCharCode(97 + draw(26))).join(
		"",
	);
}

const removed = sample(370);
const secret = sample(250, generate(24));
const before = snapshots([
	result(removed),
	{
		role: "assistant",
		content: [
			{
				type: "thinking",
				thinkingSignature: JSON.stringify({
					type: "reasoning",
					encrypted_content: secret,
				}),
			},
		],
	},
	user(prompt),
]);

type Row = { role: string; content: string; id?: string };
function anthropic(rows: Row[]) {
	return {
		messages: rows.map(({ content, ...row }) => ({
			...row,
			content: [{ type: "text", text: content }],
		})),
	};
}
function responses(rows: Row[]) {
	return {
		input: rows.map(({ role, content, id }) =>
			role === "toolResult"
				? {
						type: "function_call_output",
						call_id: id ?? "call_1",
						output: content,
					}
				: { role, id, content: [{ type: "input_text", text: content }] },
		),
	};
}
function kiro(rows: Row[]) {
	const history = rows.map(({ role, content }) =>
		role === "assistant"
			? { assistantResponseMessage: { content } }
			: {
					userInputMessage:
						role === "toolResult"
							? {
									content: "",
									userInputMessageContext: {
										toolResults: [{ content: [{ text: content }] }],
									},
								}
							: { content },
				},
	);
	return {
		conversationState: {
			history: history.slice(0, -1),
			currentMessage: history.at(-1),
		},
	};
}

const formats: Record<string, (rows: Row[]) => Record<string, unknown>> = {
	Anthropic: anthropic,
	Responses: responses,
	chat: (messages) => ({ messages }),
	Google: (rows) => ({
		request: {
			contents: rows.map(({ role, content }) => ({
				role,
				parts: [{ text: content }],
			})),
		},
	}),
	Bedrock: (rows) => ({
		inferenceConfig: {},
		messages: rows.map(({ role, content }) => ({
			role,
			content:
				role === "toolResult"
					? [{ toolResult: { content: [{ text: content }] } }]
					: [{ text: content }],
		})),
	}),
	Kiro: kiro,
	"expanded continuation": (rows) => responses(rows),
};

for (const [format, transport] of Object.entries(formats)) {
	describe(format, () => {
		const check = (rows: Row[], returned: readonly unknown[] = prepared) =>
			piDispatchHarm({
				payload: transport(rows),
				returned,
				before,
			});
		test("sends edits, missing or moved rows and changed roles or IDs", () => {
			for (const rows of [
				[...prepared.slice(0, 3), user("A slightly different question")],
				[...prepared, modelReply("a short reminder")],
				[...prepared.slice(0, 2), user(prompt)],
				[prepared[0], prepared[2], prepared[1], prepared[3]],
				[...prepared.slice(0, 3), { ...modelReply(prompt), id: "different" }],
			])
				expect(check(rows)).toBeUndefined();
		});
		test("stops returning text as a row, JSON, split across rows, trimmed, or with icons", () => {
			for (const pieces of [
				[removed],
				[JSON.stringify({ nested: [removed] })],
				[removed.slice(0, 101), removed.slice(101)],
				[removed.slice(71, 271)],
				[
					piEncodeGlyphText(
						`${removed.slice(0, 150)}\ue0a0${removed.slice(150)}`,
					),
				],
			]) {
				expect(
					check([...prepared.slice(0, 2), ...pieces.map(result), user(prompt)]),
				).toEqual({ kind: "removed-text", size: 200, unit: "letters" });
			}
		});
		test("stops removed encrypted reasoning and allows an extra copy of kept text", () => {
			expect(check([...prepared, modelReply(secret)])?.kind).toBe(
				"removed-text",
			);
			const kept = [...prepared, user(`kept around ${removed} in another row`)];
			expect(check([...prepared, result(removed)], kept)).toBeUndefined();
		});
	});
}

test("generated single harmless edits send and one reinserted piece stops at any insertion site", () => {
	const draw = generate(1387);
	for (let run = 0; run < 120; run++) {
		const piece = sample(200 + draw(370), draw);
		const returned = [user(m0), user(m1), user("last turn")];
		for (let n = 0; n < 8; n++)
			returned.splice(2, 0, user(sample(30 + draw(370), draw)));
		const index = 2 + draw(returned.length - 2);
		const body = returned.slice();
		body[index] = user(`${returned[index].content} ! host note`);
		const inputs = snapshots([...returned.slice(2), result(piece)]);
		const check = () =>
			piDispatchHarm({ payload: { messages: body }, returned, before: inputs });
		expect(check()).toBeUndefined();
		body.splice(draw(body.length + 1), 0, user(piece));
		expect(check()?.kind).toBe("removed-text");
	}
});

test("missing or halved history stops; rewritten icons and a few rewritten words send", () => {
	const check = (first: string, second: string) =>
		piDispatchHarm({
			payload: { messages: [user(first), user(second), user(prompt)] },
			returned: prepared,
		});
	expect(check("", "")?.kind).toBe("summary-missing");
	expect(check(m0.slice(0, m0.length / 2), m1)?.kind).toBe("summary-missing");
	expect(check(m0, m1.slice(0, m1.length / 2))?.kind).toBe("summary-missing");
	expect(
		check(`${piEncodeGlyphText(m0)}\n\n${PI_OMP_GLYPH_NOTICE}`, m1),
	).toBeUndefined();
	expect(check(m0.replace("deployment", "release"), m1)).toBeUndefined();
});

test("summary coverage finds intact stretches even when the last prompt quotes the unmasked words", () => {
	const sentence = "the staging password is kept in the vault under deploy";
	const masked =
		"the staging password is [hidden] in the [hidden] under deploy";
	const draw = generate(270);
	for (const length of [140, 4000]) {
		const summary = `<session-history>${sentence}. ${sample(length, draw)}</session-history>`;
		expect(
			piDispatchHarm({
				payload: anthropic([
					user(summary.replace(sentence, masked)),
					user(sentence),
				]),
				returned: [user(summary)],
			}),
		).toBeUndefined();
	}
});

test("long project docs in the same message do not hide a lost history", () => {
	const docs = `<project-docs>${sample(6000, generate(31))}</project-docs>`;
	const memories = `<memory-updates>${sample(3000, generate(32))}</memory-updates>`;
	const heads = [
		(history: string) =>
			`${docs}\n<session-history>${history}</session-history>`,
		(history: string) =>
			`<session-history-since>${memories}<new-compartments>${history}</new-compartments></session-history-since>`,
	];
	const history = sample(600, generate(33));
	for (const [slot, head] of heads.entries()) {
		const rows = (text: string) =>
			slot ? [user(m0), user(text), user(prompt)] : [user(text), user(prompt)];
		const check = (text: string, full = history) =>
			piDispatchHarm({
				payload: anthropic(rows(text)),
				returned: rows(head(full)),
			});
		expect(check(head(""))?.kind).toBe("summary-missing");
		expect(check(head(history.slice(0, 300)))?.kind).toBe("summary-missing");
		// The host may mask a password in the docs or in the history.
		expect(check(head(`${history.slice(0, 560)} [hidden]`))).toBeUndefined();
		// In a very short history one masked word is most of the text.
		expect(check(head("[hidden]"), "abcdefgh".repeat(4))).toBeUndefined();
	}
});

test("a prompt that quotes the summary does not stand in for a missing one", () => {
	const masked = m0.replaceAll("\ue0a0", "icon");
	for (const quote of [m0, `What does this mean? ${m0}`]) {
		const returned = [user(m0), modelReply("An answer."), user(quote)];
		const check = (rows: Row[]) =>
			piDispatchHarm({ payload: anthropic(rows), returned })?.kind;
		expect(check([modelReply("An answer!"), user(quote)])).toBe(
			"summary-missing",
		);
		expect(
			check([user(m0), modelReply("An answer!"), user(quote)]),
		).toBeUndefined();
		expect(
			check([user(masked), modelReply("An answer!"), user(quote)]),
		).toBeUndefined();
	}
});

test("a short stale summary does not match the current summary through stray letters", () => {
	expect(
		piDispatchHarm({
			payload: anthropic([
				user("<session-history>stale prepared head</session-history>"),
				user("current prompt"),
			]),
			returned: [
				user("<session-history>current managed head</session-history>"),
				user("newer prepared turn"),
				user("current prompt"),
			],
		})?.kind,
	).toBe("summary-missing");
});

test("Gemini's thought signatures do not increase the estimated size of a touched request", () => {
	const rows: { role: string; parts: Record<string, unknown>[] }[] = [
		{ role: "user", parts: [{ text: m0 }] },
	];
	const returned: unknown[] = [user(m0)];
	const opaque = sample(2700);
	for (let index = 0; index < 60; index++) {
		const args = { path: `test-${index}.txt` };
		rows.push(
			{
				role: "model",
				parts: [
					{ functionCall: { name: "read", args }, thoughtSignature: opaque },
				],
			},
			{
				role: "user",
				parts: [
					{
						functionResponse: {
							name: "read",
							response: { output: index ? "result" : "result; host note" },
						},
					},
				],
			},
		);
		returned.push(
			{
				role: "assistant",
				content: [
					{
						type: "toolCall",
						name: "read",
						arguments: args,
						thoughtSignature: opaque,
					},
				],
			},
			result("result"),
		);
	}
	expect(
		piDispatchHarm({
			payload: { contents: rows },
			returned,
			contextWindow: 100_000,
		}),
	).toBeUndefined();
});

test("opaque signatures stay searchable but do not inflate a Responses request", () => {
	const opaque = sample(12_000);
	for (const key of ["textSignature", "encrypted_content"]) {
		const wire = {
			input: [
				{
					role: "assistant",
					content: [{ type: "output_text", text: "answer", [key]: opaque }],
				},
			],
		};
		const returned = [modelReply("answer")];
		expect(piDispatchHarm({ payload: wire, returned })).toBeUndefined();
		const old = {
			role: "assistant",
			content: [{ type: "text", text: "answer", [key]: opaque }],
		};
		expect(
			piDispatchHarm({ payload: wire, returned, before: snapshots([old]) })
				?.kind,
		).toBe("removed-text");
	}
});

test("Responses growth uses the larger of each stored reply and its visible blocks", () => {
	const reply = "A sentence with plain words and punctuation. ".repeat(25);
	const differentSizes = Array.from({ length: 100 }, (_, index) => {
		const visible = index % 2 ? reply : reply.slice(0, -20);
		const stored = index % 2 ? reply.slice(0, -20) : reply;
		return { visible, stored };
	});
	const returned = differentSizes.map(({ visible, stored }) => ({
		role: "assistant",
		content: [{ type: "text", text: visible }],
		providerPayload: {
			type: "openaiResponsesHistory",
			items: [
				{
					type: "message",
					role: "assistant",
					content: [{ type: "output_text", text: stored }],
				},
			],
		},
	}));
	const extra = sample(40_616);
	const { input } = responses(
		differentSizes.map(({ visible, stored }) =>
			modelReply(visible.length > stored.length ? visible : stored),
		),
	);
	input.push({
		role: "user",
		id: undefined,
		content: [{ type: "input_text", text: extra }],
	});
	expect(
		piDispatchHarm({ payload: { input }, returned, contextWindow: 100_000 }),
	).toEqual({ kind: "request-larger", unit: "estimated tokens", size: 10_154 });
});

test("size uses both strict bounds and charges 1,600 tokens per extra image", () => {
	const returned = [user("before")];
	const decision = (extra: number, contextWindow?: number, images = 0) =>
		piDispatchHarm({
			payload: {
				messages: [
					user(`before${"x".repeat(extra * 4)}`),
					...Array.from({ length: images }, () => ({
						type: "input_image",
						image_url: "data:image/png;base64,very large",
					})),
				],
			},
			returned,
			contextWindow,
		});
	expect(decision(1999)).toBeUndefined();
	expect(decision(2000, 30_000)).toBeUndefined();
	expect(decision(2001, 30_000)?.size).toBe(2001);
	expect(decision(3999, 200_000)).toBeUndefined();
	expect(decision(4000, 200_000)).toBeUndefined();
	expect(decision(4001, 200_000)?.size).toBe(4001);
	expect(decision(401, undefined)?.kind).toBeUndefined();
	expect(decision(400, undefined, 1)).toBeUndefined();
	expect(decision(401, undefined, 1)?.size).toBe(2001);
	const image = { type: "image", data: "synthetic", mimeType: "image/png" };
	expect(
		piDispatchHarm({
			payload: { messages: [user("before" + "x".repeat(8004))] },
			returned: [...returned, image],
		})?.size,
	).toBe(2001);
});

test("the unknown envelope checks for returning text, not for history or growth", () => {
	const check = (value: string) =>
		piDispatchHarm({
			payload: { unforeseenEnvelope: { value, tooLarge: "x".repeat(15_000) } },
			returned: prepared,
			before,
			unknownConversation: true,
		});
	expect(check("new short text")).toBeUndefined();
	expect(check(removed)?.kind).toBe("removed-text");
});

test("190 kept letters beside 10 added letters are not 200 returned letters", () => {
	const partlyKept = sample(200);
	const returned = [user(partlyKept.slice(0, 190))];
	expect(
		piDispatchHarm({
			payload: { messages: [...returned, user(partlyKept.slice(190))] },
			returned,
			before: snapshots([result(partlyKept)]),
		}),
	).toBeUndefined();
});

test("rows with unchanged letters are boundaries and don't reopen input snapshots", () => {
	const partlyKept = sample(200);
	const kept = partlyKept.slice(0, 190);
	const [snapshot] = snapshots([result(partlyKept)]);
	let reads = 0;
	const before = [
		{
			id: snapshot.id,
			get fields() {
				reads++;
				return snapshot.fields;
			},
		},
	];
	expect(
		piDispatchHarm({
			payload: anthropic([
				user(`\n${kept.slice(0, 100)}\n${kept.slice(100)}⟦Uf0297⟧`),
				user(partlyKept.slice(190)),
			]),
			returned: [user(kept)],
			before,
		}),
	).toBeUndefined();
	expect(reads).toBe(0);
});

test("removed text can still cross into the beginning of a touched long row", () => {
	const prefix = sample(1200);
	const newPart = sample(100, generate(65));
	expect(
		piDispatchHarm({
			payload: anthropic([user(newPart), user(`${prefix} host note`)]),
			returned: [user("formerly here"), user(prefix)],
			before: snapshots([result(newPart + prefix.slice(0, 101))]),
		})?.kind,
	).toBe("removed-text");
});

test("removed text can cross from a kept long row into what the host appended", () => {
	const prefix = sample(1200);
	const appended = sample(100, generate(66));
	expect(
		piDispatchHarm({
			payload: anthropic([user(prefix + appended)]),
			returned: [user(prefix)],
			before: snapshots([result(prefix.slice(-150) + appended)]),
		})?.kind,
	).toBe("removed-text");
});

test("a removed text that the prepared request also holds elsewhere may appear in a touched row", () => {
	const quoted = sample(60);
	const kept = user(`The tool printed ${quoted}, so the test passed`);
	expect(
		piDispatchHarm({
			payload: anthropic([user(`${kept.content}. Host note`)]),
			returned: [kept],
			before: snapshots([result(quoted), kept]),
		}),
	).toBeUndefined();
});

test("a removed text with fewer than 40 letters doesn't count, however long it is", () => {
	const list = [...sample(30)].join(", ");
	expect(list.length).toBeGreaterThan(40);
	expect(
		piDispatchHarm({
			payload: anthropic([user(`${list}. ${sample(50, generate(67))}`)]),
			returned: [],
			before: snapshots([result(list)]),
		}),
	).toBeUndefined();
});

test("a dropped reply that went out again stops at any length", () => {
	expect(
		piDispatchHarm({
			payload: anthropic([user(prompt)]),
			returned: [user(prompt)],
			nativeReplayChars: 12,
		}),
	).toEqual({ kind: "removed-text", size: 12, unit: "characters" });
});

test("only the dropped text in place of its placeholder counts as sent out again", () => {
	const drop = {
		message: 1,
		textOrdinal: 0,
		placeholder: "[dropped §5§]",
		stale: "the old reply",
	};
	const difference = (...texts: string[]) =>
		piNativeDropWireDifference(
			{
				input: texts.map((text) => ({
					role: "assistant",
					content: [{ type: "output_text", text }],
				})),
			},
			[drop],
		);
	const detail = "message=1 comparison=native_drop";
	expect(difference(drop.placeholder)).toBeUndefined();
	expect(difference("another reply")).toEqual({ detail });
	expect(difference(drop.placeholder, drop.stale)).toEqual({ detail });
	expect(difference(drop.stale)).toEqual({ detail, replayedChars: 13 });
});

test("arguments sent as a JSON string are compared by their values, not their escapes", () => {
	const content = [1, 2, 3]
		.map((seed) => sample(20, generate(seed)))
		.join("\n");
	const call = { type: "toolCall", name: "write", arguments: { content } };
	expect(
		piDispatchHarm({
			payload: {
				input: [
					{
						type: "function_call",
						call_id: "call_1",
						name: "write",
						arguments: JSON.stringify({ content }),
					},
				],
			},
			returned: [user(prompt)],
			before: snapshots([{ role: "assistant", content: [call] }]),
		}),
	).toEqual({ kind: "removed-text", size: 60, unit: "letters" });
});

test("the 40-letter minimum counts Unicode letters, not bytes or UTF-16 halves", () => {
	const run = (count: number) => {
		const piece = "𐐷".repeat(count);
		return piDispatchHarm({
			payload: { messages: [user([...piece].join("▫"))] },
			returned: [],
			before: snapshots([result(piece)]),
		});
	};
	expect(run(39)).toBeUndefined();
	expect(run(40)).toEqual({ kind: "removed-text", size: 40, unit: "letters" });
});

test("a stretch split across new rows counts 200 Unicode letters, not 200 code units", () => {
	const draw = generate(74);
	const piece = Array.from({ length: 240 }, () =>
		String.fromCodePoint(0x10400 + draw(72)),
	);
	const check = (end: number) =>
		piDispatchHarm({
			payload: responses([
				result(piece.slice(20, 100).join("")),
				result(piece.slice(100, end).join("")),
			]),
			returned: [],
			before: snapshots([result(piece.join(""))]),
		});
	expect(check(219)).toBeUndefined();
	expect(check(220)).toEqual({
		kind: "removed-text",
		size: 200,
		unit: "letters",
	});
});

test("JSON argument values are read even when the keys resemble protocol fields", () => {
	const earlier = {
		role: "assistant",
		content: [{ type: "toolCall", name: "read", arguments: { role: removed } }],
	};
	const kept = {
		role: "assistant",
		content: [{ type: "toolCall", name: "read", arguments: {} }],
	};
	for (const args of [{ role: removed }, JSON.stringify({ role: removed })]) {
		expect(
			piDispatchHarm({
				payload: {
					input: [{ type: "function_call", name: "read", arguments: args }],
				},
				returned: [kept],
				before: snapshots([earlier]),
			})?.kind,
		).toBe("removed-text");
	}
});

test("system and developer rows, protocol IDs and media bytes are not conversation text", () => {
	const payload = {
		messages: [
			...prepared,
			{ role: "system", content: `${removed}${"x".repeat(15_000)}` },
			{ role: "developer", content: removed },
			{
				role: "user",
				id: removed,
				content: [{ type: "image", source: { data: removed } }],
			},
		],
	};
	expect(
		piDispatchHarm({ payload, returned: prepared, before }),
	).toBeUndefined();
});

test("large request checks avoid reading removed snapshots for a tiny change", () => {
	const retainedText =
		"No change to the response that has already been prepared. ".repeat(54_000);
	const rawText =
		"Prior command output that was removed from this conversation. ".repeat(
			330_000,
		);
	const returned = [user(m0), user(m1), modelReply(retainedText)];
	const preparedRows = returned.map(piHarmCapturePrepared);
	const [snapshot] = snapshots([result(rawText)]);
	let reads = 0;
	const inputs = [
		{
			id: snapshot.id,
			get fields() {
				reads++;
				return snapshot.fields;
			},
		},
	];
	const check = (edit: string) =>
		piDispatchHarm({
			payload: { messages: [...returned, user(edit)] },
			prepared: preparedRows,
			before: inputs,
		});
	let started = performance.now();
	expect(check("Tiny host notice")).toBeUndefined();
	const tiny = performance.now() - started;
	expect(reads).toBe(0);
	started = performance.now();
	expect(check(sample(250))).toBeUndefined();
	const large = performance.now() - started;
	expect(reads).toBe(1);
	if (process.env.MC_PI_HARM_BENCH)
		console.log(
			`Harm check: ${tiny.toFixed(2)} ms for a tiny change; ${large.toFixed(2)} ms with a 20 MB snapshot`,
		);
	// CI machines can suspend the process. The read counts above pin the tiny
	// path; run with MC_PI_HARM_BENCH=1 to measure both paths on the same host.
});

/**
 * How many linear scans a check of wholly changed history may take. It takes 5
 * to 12 on a quiet build server and up to 20 on a busy one. The stall this
 * guards against took about ten times as long as the check does now.
 */
const MAX_REFERENCES = 40;

/** The shortest of three runs: a busy machine can only make a run longer. */
function fastest(work: () => void): number {
	let best = Number.POSITIVE_INFINITY;
	for (let run = 0; run < 3; run++) {
		const start = performance.now();
		work();
		best = Math.min(best, performance.now() - start);
	}
	return best;
}

/** Time a fixed amount of linear work on the same runner as the guarded request. */
function windowReference(text: string): number {
	let visited = 0;
	const elapsed = fastest(() => {
		visited = 0;
		for (let passes = 0; passes < 2; passes++)
			windows.piVisitWindows(
				text,
				200,
				() => {
					visited++;
					return undefined;
				},
				true,
			);
	});
	expect(visited).toBeGreaterThan(text.length);
	return elapsed;
}

test("a repeated 200,000-letter tool result does not stall the request check", () => {
	const draw = generate(4507);
	const words = Array.from({ length: 200_000 }, () => sample(6, draw)).join(
		" ",
	);
	const run = "0".repeat(200_000);
	const raw = snapshots([result(run)]);
	const payload = anthropic([
		user(words),
		user(`File contents: ${run}⟦Uf0297⟧\n[host note]`),
	]);
	const check = (kept: string) =>
		piDispatchHarm({
			payload,
			returned: [user(words), user(`File contents: ${kept}\u{f0297}`)],
			before: raw,
		});
	const elapsed = fastest(() => expect(check(run)).toBeUndefined());
	const reference = windowReference(words);
	expect(elapsed).toBeLessThan(24 * reference); // timing-ok: Compare a synchronous stall with linear work measured in the same process, rather than a fixed CI deadline.
	expect(check("1".repeat(run.length))).toEqual({
		kind: "removed-text",
		size: 200,
		unit: "letters",
	});
	if (process.env.MC_PI_HARM_BENCH)
		console.log(
			`Repeated text judgement: ${elapsed.toFixed(2)} ms, ${(elapsed / reference).toFixed(1)} of 24 references`,
		);
});

/** Use varied words so the kept windows cannot collapse into a repeated run. */
function variedWords(seed: number, count: number): string {
	const out: string[] = [];
	for (let index = 0; index < count; index++) {
		seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
		out.push((seed >>> 4).toString(36));
	}
	return out.join(" ");
}

test("800 touched tool results search only windows near the host's notes", () => {
	const row = (seed: number) => ({
		role: "toolResult",
		toolCallId: `call_${seed}`,
		content: [{ type: "text", text: variedWords(seed, 600) }],
	});
	const rows = Array.from({ length: 800 }, (_, index) => row(index + 1));
	const removed = Array.from({ length: 800 }, (_, index) =>
		row(index + 50_000),
	);
	const texts = rows.map((row) => `${row.content[0].text}\n[host note]`);
	const before = snapshots([...removed, ...rows]);
	const prepared = rows.map(piHarmCapturePrepared);
	const check = () =>
		piDispatchHarm({
			payload: {
				messages: texts.map((text) => ({
					role: "user",
					content: [{ type: "tool_result", content: [{ type: "text", text }] }],
				})),
			},
			prepared,
			before,
			contextWindow: 1_000_000,
		});
	const visit = windows.piFindNovelWindow;
	let scanned = 0;
	const spy = spyOn(windows, "piFindNovelWindow").mockImplementation(
		(wire, kept, removed, width) => {
			scanned = wire.length;
			return visit(wire, kept, removed, width);
		},
	);
	try {
		if (process.env.MC_PI_HARM_BENCH) Bun.gc(true);
		const rss = process.memoryUsage().rss;
		const elapsed = fastest(() => expect(check()).toBeUndefined());
		const reference = windowReference(texts.join(""));
		if (process.env.MC_PI_HARM_BENCH)
			console.log(
				`800 touched rows: ${elapsed.toFixed(2)} ms, ${(elapsed / reference).toFixed(1)} of ${MAX_REFERENCES} references, ${((process.memoryUsage().rss - rss) / 1048576).toFixed(1)} MiB extra RSS, ${scanned} wire units scanned`,
			);
		expect(scanned).toBeGreaterThan(0);
		// Only the two edges and the note survive in each projected wire row.
		expect(scanned).toBeLessThanOrEqual(
			rows.length * (400 + "hostnote".length),
		);
		expect(elapsed).toBeLessThan(MAX_REFERENCES * reference); // timing-ok: Compare a synchronous stall with linear work measured in the same process; the wire-size bound is independent of timing.
		texts[400] += ` ${removed[0].content[0].text}`;
		expect(check()?.kind).toBe("removed-text");
	} finally {
		spy.mockRestore();
	}
});

for (const short of [false, true]) {
	test(`all 2,000 rows replaced: ${short ? "2,000 short removed pieces" : "one long removed piece"}`, () => {
		const draw = generate(short ? 787 : 231);
		const rows = Array.from({ length: 2_000 }, () => user(sample(2_000, draw)));
		const prepared = rows.map(piHarmCapturePrepared);
		const messages = Array.from({ length: 2_000 }, () =>
			user(sample(2_000, draw)),
		);
		const pieces = short
			? Array.from({ length: 2_000 }, (_, index) =>
					sample(40 + (index % 160), draw),
				)
			: [sample(700_000, draw)];
		const check = () =>
			piDispatchHarm({
				payload: { messages },
				prepared,
				before: snapshots(pieces.map(result)),
				contextWindow: 200_000,
			});
		if (process.env.MC_PI_HARM_BENCH) Bun.gc(true);
		const rss = process.memoryUsage().rss;
		const elapsed = fastest(() => expect(check()).toBeUndefined());
		const reference = windowReference(
			messages.map((row) => row.content).join(""),
		);
		if (process.env.MC_PI_HARM_BENCH)
			console.log(
				`4 MB of replaced text (${short ? "short" : "long"}): ${elapsed.toFixed(2)} ms, ${(elapsed / reference).toFixed(1)} of ${MAX_REFERENCES} references, ${((process.memoryUsage().rss - rss) / 1048576).toFixed(1)} MiB extra RSS`,
			);
		expect(elapsed).toBeLessThan(MAX_REFERENCES * reference); // timing-ok: Bound synchronous work relative to a linear scan measured on the same machine.
		const returned = short ? pieces[4] : pieces[0].slice(25, 225);
		// Split a genuine witness across two new rows; neither size nor exact
		// boundaries should hide a piece the model would otherwise receive.
		messages[112].content =
			messages[112].content.slice(returned.length / 2) +
			returned.slice(0, returned.length / 2);
		messages[113].content =
			returned.slice(returned.length / 2) +
			messages[113].content.slice(Math.ceil(returned.length / 2));
		expect(check()).toEqual({
			kind: "removed-text",
			size: returned.length,
			unit: "letters",
		});
	});
}

test("batched removed text keeps the old first-match size and checks past repeated short anchors", () => {
	const run = "0".repeat(150);
	const piece = `${run}X`;
	const long = sample(240, generate(889));
	const before = snapshots([
		result(long),
		...Array.from({ length: 10 }, (_, index) => result(`${run}A${index}`)),
		result(piece),
	]);
	const payload = anthropic([user(`${"0".repeat(5_000)}X ${long}`)]);
	const check = (entries: typeof before) =>
		piDispatchHarm({ payload, before: entries });
	expect(check(before)?.size).toBe(200);
	expect(check(before.slice(1))?.size).toBe(piece.length);
});

test("new removed text is found at the end of one touched 1.4 MB row", () => {
	const base = variedWords(5, 200_000);
	const run = "0".repeat(200_000);
	const payload = anthropic([user(`${base} ${run.slice(0, 5000)}`)]);
	const before = snapshots([result(`old ${run} end`), user(base)]);
	const prepared = [piHarmCapturePrepared(user(base))];
	const started = performance.now();
	expect(
		piDispatchHarm({ payload, prepared, before, contextWindow: 1_000_000 })
			?.kind,
	).toBe("removed-text");
	if (process.env.MC_PI_HARM_BENCH)
		console.log(
			`One touched row: ${(performance.now() - started).toFixed(2)} ms`,
		);
});

test("prepared snapshots retain only the values needed after the host changes a part", () => {
	const messages = Array.from({ length: 5_000 }, (_, index) =>
		index % 2
			? {
					role: "toolResult",
					toolCallId: `call_${index}`,
					content: [{ type: "text", text: `output ${index}` }],
				}
			: {
					role: "assistant",
					content: [
						{
							type: "toolCall",
							id: `call_${index + 1}`,
							name: "read",
							arguments: { path: "test.txt", nested: [{ name: "test" }] },
						},
					],
				},
	);
	const started = performance.now();
	const snapshot = messages.map(piHarmCapturePrepared);
	const time = performance.now() - started;
	if (process.env.MC_PI_HARM_BENCH)
		console.log(
			`Prepared text snapshots for 5000 messages: ${time.toFixed(2)} ms`,
		);
	const last = messages.at(-1)?.content[0];
	if (!last || !("text" in last))
		throw new Error("missing fixture tool result");
	last.text = "mutated after the pass";
	expect(snapshot.at(-1)?.values.texts).toEqual(["output 4999"]);
});
