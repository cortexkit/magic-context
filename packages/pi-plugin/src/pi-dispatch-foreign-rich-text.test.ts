import { describe, expect, test } from "bun:test";
import { piCheckPreparedDispatch } from "./pi-dispatch-acceptance";
import {
	piForeignEvidence,
	piProtectPreparedRows,
} from "./pi-dispatch-foreign";
import { piPreparedStructure } from "./pi-dispatch-structure";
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
	const check = (returned: Message[], typedWire: string) => {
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
			user(FOREIGN),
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
