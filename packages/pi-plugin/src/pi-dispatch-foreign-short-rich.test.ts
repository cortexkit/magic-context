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

/*
 * Another extension (the Superpowers form) adds a text user row after Magic
 * Context's pass on every request. The full-request check accepts such a row
 * unless it is session content. A session user message whose rich copy holds
 * an atom without an outline (a secret mention, an atom kind the plugin does
 * not know) is matched by its exact strings in order. With no string, or only
 * a short one, every added row would match, and the session index keeps the
 * message for the rest of the session, so every later turn would be refused.
 * Such a message identifies no row: the added row is accepted, as it is beside
 * an ordinary typed message.
 */

const FOREIGN = "Superpowers bootstrap: use your skills. Not session history.";
const secret = { type: "secret", id: "made-up-key" };
const future = { type: "chip", id: "c1", label: "from a newer host" };
type Message = Record<string, unknown>;

function check(
	api: "anthropic-messages" | "google-generative-ai",
	earlier: Message,
	typedWire: string,
) {
	// Session: an earlier message (the one under test), an answer, and a
	// newly typed plain message that this request carries.
	const raw: Message[] = [
		{ ...earlier, timestamp: 1 },
		{
			role: "assistant",
			api,
			provider: "test",
			model: "test",
			timestamp: 2,
			stopReason: "stop",
			content: [{ type: "text", text: "first answer" }],
		},
		{
			role: "user",
			content: [{ type: "text", text: "a later ordinary question" }],
			timestamp: 3,
		},
	];
	const ids = ["e0", "e1", "e2"];
	const tagged = structuredClone(raw);
	const firstText = (tagged[0].content as { text: string }[])[0].text;
	tagged[0].content = [{ type: "text", text: `§1§ ${firstText}` }];
	tagged[2].content = [{ type: "text", text: "§3§ a later ordinary question" }];
	const snapshot = snapshotPiRichTextRows(raw, ids);
	if (snapshot)
		settlePiRichTextRows({
			messages: tagged,
			entryIds: ids,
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
	const prepared = piPreparedStructure(
		tagged,
		{ api, provider: "test", id: "test" },
		"omp",
	);
	const evidence = piForeignEvidence(branch, raw);
	if (!evidence) throw new Error("no evidence");
	piProtectPreparedRows(evidence, tagged, prepared);
	const rows = [
		user(typedWire),
		google
			? { role: "model", parts: [{ text: "first answer" }] }
			: {
					role: "assistant",
					content: [{ type: "text", text: "first answer" }],
				},
		user("§3§ a later ordinary question"),
		user(FOREIGN),
	];
	const payload = google
		? { contents: rows }
		: {
				messages: rows,
				system: [{ type: "text", text: "system" }],
				max_tokens: 100,
			};
	const result = piCheckPreparedDispatch(payload, prepared, evidence);
	return result;
}

const CASES: [string, Message, string][] = [
	[
		"a message that is only a secret mention",
		{
			role: "user",
			content: [{ type: "text", text: "@s:made-up-key" }],
			richText: [secret],
		},
		"§1§ $$MADEUPKEY_ABC:L$$",
	],
	[
		"a message that is only an atom kind from a newer host",
		{
			role: "user",
			content: [{ type: "text", text: "from a newer host" }],
			richText: [future],
		},
		"§1§ <CHIP/>",
	],
	[
		"a secret mention behind one short common word",
		{
			role: "user",
			content: [{ type: "text", text: "use @s:made-up-key" }],
			richText: ["use ", secret],
		},
		"§1§ use $$MADEUPKEY_ABC:L$$",
	],
	[
		"control: a secret mention inside ordinary words",
		{
			role: "user",
			content: [
				{ type: "text", text: "please deploy with @s:made-up-key tonight" },
			],
			richText: ["please deploy with ", secret, " tonight"],
		},
		"§1§ please deploy with $$MADEUPKEY_ABC:L$$ tonight",
	],
	[
		"control: an ordinary plain typed message",
		{
			role: "user",
			content: [{ type: "text", text: "an ordinary message" }],
		},
		"§1§ an ordinary message",
	],
];

for (const api of ["anthropic-messages", "google-generative-ai"] as const)
	describe(`${api}: an extension's added row beside an earlier rich message`, () => {
		for (const [name, earlier, wire] of CASES)
			test(`${name}: the added row is accepted`, () => {
				const result = check(api, earlier, wire);
				expect(result.mismatch).toBeUndefined();
				expect(result.foreign?.count).toBe(1);
			});
	});
