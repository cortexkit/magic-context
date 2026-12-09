import { describe, expect, test } from "bun:test";
import { piCheckPreparedDispatch } from "./pi-dispatch-acceptance";
import {
	piForeignEvidence,
	piMaterializeForeignEvidence,
	piProtectPreparedRows,
} from "./pi-dispatch-foreign";
import { piPreparedStructure } from "./pi-dispatch-structure";
import { piForeignSessionContent } from "./pi-foreign-session-index";
import {
	settlePiRichTextRows,
	snapshotPiRichTextRows,
} from "./rich-text-rows-pi";

// A second extension (Superpowers, issue 895) adds a text user row after Magic
// Context's pass; the full-request check accepts up to four such rows when they
// are not session content. On Oh My Pi 19.4.2+ the host sends a typed message
// from its rich text. While that row went out untagged it equalled session
// text, so the rule took it for a copy of session content and refused every
// request. With the settle step the row carries its tag again.

const FOREIGN = "Superpowers bootstrap: use your skills. Not session history.";
const image = { type: "image", n: 1, ref: 1, dims: { w: 1, h: 1 } };
const mention = {
	type: "mention",
	url: "issue://7",
	category: "vcs",
	label: "#7",
};

type Message = Record<string, unknown>;

function scenario(
	api: "google-generative-ai" | "anthropic-messages",
	typed: Message,
) {
	const raw: Message[] = [
		{ role: "user", content: "first session prompt", timestamp: 1 },
		{
			role: "assistant",
			api,
			provider: "test",
			model: "test",
			timestamp: 2,
			stopReason: "stop",
			content: [{ type: "text", text: "first answer" }],
		},
		{ ...typed, timestamp: 3 },
	];
	// What Magic Context's pass returns before the settle step: tags in content.
	const tagged = structuredClone(raw);
	tagged[0].content = "§1§ first session prompt";
	const typedText = (tagged[2].content as { text: string }[])[0].text;
	tagged[2].content = [{ type: "text", text: `§3§ ${typedText}` }];
	const settled = structuredClone(tagged);
	const snapshot = snapshotPiRichTextRows(raw, ["e0", "e1", "e2"]);
	if (!snapshot) throw new Error("no snapshot");
	settlePiRichTextRows({
		messages: settled,
		entryIds: ["e0", "e1", "e2"],
		snapshot,
		report: () => {},
	});
	const google = api === "google-generative-ai";
	const user = (text: string) =>
		google
			? { role: "user", parts: [{ text }] }
			: { role: "user", content: text };
	const branch = raw.map((message, index) => ({
		type: "message",
		id: `e${index}`,
		message,
	}));
	const check = (
		returned: Message[],
		typedWire: string,
		extra: string | string[] = FOREIGN,
	) => {
		const prepared = piPreparedStructure(
			returned,
			{ api, provider: "test", id: "test" },
			"omp",
		);
		const evidence = piForeignEvidence(branch, raw);
		if (!evidence) throw new Error("no evidence");
		piProtectPreparedRows(evidence, returned, prepared);
		const rows = [
			user("§1§ first session prompt"),
			google
				? { role: "model", parts: [{ text: "first answer" }] }
				: {
						role: "assistant",
						content: [{ type: "text", text: "first answer" }],
					},
			user(typedWire),
			...[extra].flat().map(user),
		];
		const payload = google
			? { contents: rows }
			: {
					messages: rows,
					system: [{ type: "text", text: "system" }],
					max_tokens: 100,
				};
		return piCheckPreparedDispatch(payload, prepared, evidence);
	};
	return { tagged, settled, check };
}

for (const api of ["google-generative-ai", "anthropic-messages"] as const)
	describe(`${api}: a rich typed message beside an extension's added row`, () => {
		test("sent untagged from rich text (before the step), the row reads as session content", () => {
			const typed = {
				role: "user",
				content: [{ type: "text", text: "typed message issue://7" }],
				richText: ["typed message ", mention],
			};
			const s = scenario(api, typed);
			// The host sends the plain copy of the list, not the tagged content.
			const result = s.check(s.tagged, "typed message issue://7");
			expect(result.mismatch).toBeDefined();
			expect(JSON.stringify(result)).toContain("session-content");
		});

		test("settled, the row carries its tag and the added row is accepted", () => {
			const typed = {
				role: "user",
				content: [{ type: "text", text: "typed message issue://7" }],
				richText: ["typed message ", mention],
			};
			const s = scenario(api, typed);
			expect("richText" in s.settled[2]).toBe(false);
			const result = s.check(s.settled, "§3§ typed message issue://7");
			expect(result.mismatch).toBeUndefined();
			expect(result.foreign?.count).toBe(1);
		});

		test("a rendered atom keeps the list; its tagged row is an anchor and the added row is accepted", () => {
			const typed = {
				role: "user",
				content: [{ type: "text", text: "look  please" }],
				richText: ["look ", image, " please"],
			};
			const s = scenario(api, typed);
			expect(s.settled[2].richText).toEqual([
				"§3§ ",
				"look ",
				image,
				" please",
			]);
			const result = s.check(
				s.settled,
				'§3§ look <IMG id="1" size="1x1"/> please',
			);
			expect(result.mismatch).toBeUndefined();
			expect(result.foreign?.count).toBe(1);
		});
	});

// A copy of a session message must never pass as a row another extension
// added. The host sends a message that keeps its rich text in its rendered
// form (an <ATT> element for a wrapped paste, an <MDL> element for a bound
// model mention), which the message's content does not hold; the session
// content test knows that form too.
const paste = {
	type: "paste",
	n: 1,
	ref: 1,
	wrapped: true,
	content: "paste text",
};
const boundModel = { type: "model", selector: "a/b", agent: "m1", name: "B" };
const secret = { type: "secret", id: "made-up-key" };
const KEPT: [string, Message, string][] = [
	[
		"wrapped paste",
		{
			role: "user",
			content: [{ type: "text", text: "see paste text end" }],
			richText: ["see ", paste, " end"],
		},
		'see <ATT id="1">\npaste text\n</ATT> end',
	],
	[
		"bound model mention",
		{
			role: "user",
			content: [{ type: "text", text: "ask ^a/b now" }],
			richText: ["ask ", boundModel, " now"],
		},
		'ask <MDL id="1" agent="m1" name="B"/> now',
	],
	[
		"plain list whose content differed",
		{
			role: "user",
			content: [{ type: "text", text: " typed message issue://7" }],
			richText: ["typed message ", mention],
		},
		"typed message issue://7",
	],
];
for (const api of ["google-generative-ai", "anthropic-messages"] as const)
	describe(`${api}: session content in the form the host sends it`, () => {
		for (const [name, typed, rendered] of KEPT) {
			test(`an untagged copy of a ${name} row is refused as session content`, () => {
				const s = scenario(api, typed);
				expect(Array.isArray(s.settled[2].richText)).toBe(true);
				for (const copy of [
					rendered,
					`<!-- +2h -->\n${rendered}`,
					`${rendered}\n\n<ctx-search-hint>H</ctx-search-hint>`,
					// A tag label the session does not hold, alone and before a
					// time marker, is read off as the plugin's own would be.
					`§77§ ${rendered}`,
					`§77§ <!-- +2h -->\n${rendered}`,
				]) {
					const result = s.check(s.settled, `§3§ ${rendered}`, copy);
					expect(result.mismatch).toBeDefined();
					expect(JSON.stringify(result)).toContain("session-content");
				}
			});
			// The test reads each added row alone (pi-dispatch-foreign-split.test.ts
			// pins the same limit for a message without rich text).
			test(`a ${name} row's rendered copy split over two added rows is not recognised (the stated limit)`, () => {
				const s = scenario(api, typed);
				const cut = Math.floor(rendered.length / 2);
				const result = s.check(s.settled, `§3§ ${rendered}`, [
					rendered.slice(0, cut),
					rendered.slice(cut),
				]);
				expect(result.mismatch).toBeUndefined();
				expect(result.foreign?.count).toBe(2);
			});
			test(`a real foreign row beside a ${name} row is accepted`, () => {
				const s = scenario(api, typed);
				const result = s.check(s.settled, `§3§ ${rendered}`);
				expect(result.mismatch).toBeUndefined();
				expect(result.foreign?.count).toBe(1);
			});
		}
		test("a secret mention has no outline: a row holding the message's strings in order is refused", () => {
			const s = scenario(api, {
				role: "user",
				content: [
					{ type: "text", text: "please deploy with @s:made-up-key tonight" },
				],
				richText: ["please deploy with ", secret, " tonight"],
			});
			const copy = "please deploy with $$MADEUPKEY_ABC:L$$ tonight";
			const wire = `§3§ ${copy}`;
			expect(s.check(s.settled, wire, copy).mismatch).toBeDefined();
			expect(JSON.stringify(s.check(s.settled, wire, copy))).toContain(
				"session-content",
			);
			expect(s.check(s.settled, wire).mismatch).toBeUndefined();
		});
		// Strings that short occur in almost any text; matched alone they would
		// make every row another extension adds session content for the rest of
		// the session. Sixteen characters that are not white space is where a
		// message starts to identify a row.
		for (const [name, richText, plain, copy, refused] of [
			[
				"15 characters",
				["deploy with ", secret, " tonig"],
				"deploy with @s:made-up-key tonig",
				"deploy with $$MADEUPKEY_ABC:L$$ tonig",
				false,
			],
			[
				"16 characters",
				["deploy with ", secret, " tonigh"],
				"deploy with @s:made-up-key tonigh",
				"deploy with $$MADEUPKEY_ABC:L$$ tonigh",
				true,
			],
		] as const)
			test(`a secret mention with ${name} around it: its own copy as an added row is ${refused ? "refused" : "accepted (the stated limit)"}`, () => {
				const s = scenario(api, {
					role: "user",
					content: [{ type: "text", text: plain }],
					richText: [...richText],
				});
				const result = s.check(s.settled, `§3§ ${copy}`, copy);
				if (refused) {
					expect(result.mismatch).toBeDefined();
					expect(JSON.stringify(result)).toContain("session-content");
				} else {
					expect(result.mismatch).toBeUndefined();
					expect(result.foreign?.count).toBe(1);
				}
			});
	});

describe("rendered session forms come from the stored entries and from the hook input", () => {
	const stored = {
		role: "user",
		content: [{ type: "text", text: "see paste text end" }],
		richText: ["see ", paste, " end"],
		timestamp: 1,
	};
	const copy = 'see <ATT id="1">\npaste text\n</ATT> end';
	test("a message only in the stored entries (cut from the request) is known", () => {
		const evidence = piForeignEvidence(
			[{ type: "message", id: "e0", message: stored }],
			[],
		);
		expect(piMaterializeForeignEvidence(evidence)).toBe(true);
		expect(piForeignSessionContent(evidence, copy, { role: "user" })).toBe(
			true,
		);
	});
	test("a message only in the hook input (not yet stored) is known", () => {
		const evidence = piForeignEvidence([], [stored]);
		expect(piMaterializeForeignEvidence(evidence)).toBe(true);
		expect(piForeignSessionContent(evidence, copy, { role: "user" })).toBe(
			true,
		);
	});
	test("a session without rich text builds no rendered forms", () => {
		const plain = {
			role: "user",
			content: [{ type: "text", text: "see paste text end" }],
			timestamp: 1,
		};
		const evidence = piForeignEvidence(
			[{ type: "message", id: "e0", message: plain }],
			[plain],
		);
		expect(piMaterializeForeignEvidence(evidence)).toBe(true);
		expect(evidence.richForms).toBeUndefined();
		expect(piForeignSessionContent(evidence, copy, { role: "user" })).toBe(
			false,
		);
	});
});
