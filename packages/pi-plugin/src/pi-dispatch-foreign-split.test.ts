import { describe, expect, test } from "bun:test";
import { piCheckPreparedDispatch } from "./pi-dispatch-acceptance";
import { piPreparedStructure } from "./pi-dispatch-structure";
import {
	piForeignEvidence,
	piProtectPreparedRows,
} from "./pi-foreign-session-index";

// The full-request check accepts up to four user rows that another extension
// adds after Magic Context's pass, unless a row is session content. It asks
// that of each added row alone: a row that is, whole, a form in which the host
// sends a session user message is refused, and a row that holds only part of
// one is not recognised. The session's own rows are still each compared
// exactly, so a split copy cannot replace or hide a session message; it can
// only add session text again, which an extension could equally do reworded.
// These tests pin that limit for a message without rich text (rich-text forms:
// pi-dispatch-foreign-rich-text.test.ts).

type Message = Record<string, unknown>;
const SECOND = "second session prompt with enough words to split";

function scenario(api: "google-generative-ai" | "anthropic-messages") {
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
		{ role: "user", content: [{ type: "text", text: SECOND }], timestamp: 3 },
	];
	// What Magic Context's pass returns: tags in content.
	const returned = structuredClone(raw);
	returned[0].content = "§1§ first session prompt";
	returned[2].content = [{ type: "text", text: `§3§ ${SECOND}` }];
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
	return (added: string[]) => {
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
			user(`§3§ ${SECOND}`),
			...added.map(user),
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
}

for (const api of ["google-generative-ai", "anthropic-messages"] as const)
	describe(`${api}: the session-content test compares whole rows`, () => {
		test("a whole copy of a session message in an added row is refused", () => {
			const check = scenario(api);
			// Untagged it is session content; tagged it equals the prepared row.
			for (const [copy, reason] of [
				[SECOND, "session-content"],
				[`§3§ ${SECOND}`, "prepared-row"],
			]) {
				const result = check([copy]);
				expect(result.mismatch).toBeDefined();
				expect(JSON.stringify(result)).toContain(`reason=${reason}`);
			}
		});

		test("a session message split byte for byte over two added rows is not recognised (the stated limit)", () => {
			const check = scenario(api);
			const cut = SECOND.indexOf(" enough");
			const head = SECOND.slice(0, cut);
			const tail = SECOND.slice(cut);
			expect(head + tail).toBe(SECOND);
			const result = check([head, tail]);
			expect(result.mismatch).toBeUndefined();
			expect(result.foreign?.count).toBe(2);
		});
	});
