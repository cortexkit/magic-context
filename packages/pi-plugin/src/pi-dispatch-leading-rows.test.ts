import { describe, expect, test } from "bun:test";
import { IssuePrivacy } from "../../cli/src/lib/issue-privacy";
import { logPiDispatchMismatch } from "./pi-dispatch-diagnostic";
import {
	piKeepsDeveloperSessionRows,
	piLeadingSessionRows,
} from "./pi-dispatch-leading-rows";
import {
	type PiPreparedStructure,
	piPreparedStructureMismatch,
	preparePiDispatch,
} from "./pi-dispatch-structure";

// Shapes follow what Oh My Pi's Codex Responses converter sends for a native
// subagent with autoloaded skills and a file mention: base instructions as
// leading developer items, one developer item per skill, the assignment as a
// user item and the text files as one developer item.
const codex = {
	api: "openai-codex-responses",
	provider: "openai-codex",
	id: "gpt-5",
};
const skill = (index: number, extra: Record<string, unknown> = {}) => ({
	role: "custom",
	customType: "skill-prompt",
	content: `skill body ${index}`,
	display: false,
	timestamp: index,
	...extra,
});
const prompt = (text = "task", timestamp = 20) => ({
	role: "user",
	content: [{ type: "text", text }],
	timestamp,
});
const mention = {
	role: "fileMention",
	files: [{ path: "payload.txt", content: "file body" }],
	timestamp: 21,
};
const dev = (text: string) => ({
	role: "developer",
	content: [{ type: "input_text", text }],
});
const instructions = (text = "base instructions") => ({
	type: "message",
	...dev(text),
});
const user = (text: string) => ({
	role: "user",
	content: [{ type: "input_text", text }],
});
const assistantItem = (text: string) => ({
	type: "message",
	role: "assistant",
	status: "completed",
	content: [{ type: "output_text", text, annotations: [] }],
});
const skills = [1, 2, 3, 4, 5, 6].map((index) => skill(index));
const wireSkills = [1, 2, 3, 4, 5, 6].map((index) =>
	dev(`skill body ${index}`),
);
const wireFile = dev('<file path="payload.txt">\nfile body\n</file>');

function prepare(messages: unknown[], model: { api: string } = codex) {
	const structure = preparePiDispatch(
		messages,
		{ provider: "test", id: "test", ...model },
		true,
	).structure;
	expect(structure).toBeDefined();
	return structure as PiPreparedStructure;
}
const childPlan = () => prepare([...skills, prompt(), mention]);
const check = (input: unknown[], plan: PiPreparedStructure) =>
	piPreparedStructureMismatch({ input }, plan);
function logged(input: unknown[], plan: PiPreparedStructure) {
	const mismatch = check(input, plan) ?? "";
	expect(mismatch).not.toBe("");
	const lines: string[] = [];
	logPiDispatchMismatch({ input }, plan, mismatch, (line) => lines.push(line));
	return { mismatch, lines };
}

describe("rows the prepared side expects as leading developer items", () => {
	const k = (messages: unknown[], model: { api: string } = codex) =>
		prepare(messages, model).leadingSessionRows ?? 0;

	test("autoloaded skills and a text file mention in front of the assignment", () => {
		expect(k([...skills, prompt(), mention])).toBe(6);
		expect(k([mention, prompt()])).toBe(1);
	});

	test("a skill the user invoked is sent as user, so nothing is expected", () => {
		expect(k([skill(1, { attribution: "user" }), skill(2), prompt()])).toBe(0);
	});

	test("an image-only file mention is sent as user and ends the count", () => {
		const image = {
			role: "fileMention",
			files: [
				{
					path: "shot.png",
					image: { type: "image", data: "AAAA", mimeType: "image/png" },
				},
			],
			timestamp: 3,
		};
		expect(k([skill(1), image, skill(2), prompt()])).toBe(1);
	});

	test("the text half of an image-bearing custom message counts, its image half ends the count", () => {
		const mixed = skill(1, {
			content: [
				{ type: "text", text: "with image" },
				{ type: "image", data: "AAAA", mimeType: "image/png" },
			],
		});
		expect(k([mixed, skill(2), prompt()])).toBe(1);
	});

	test("custom rows the host leaves out are not prepared rows", () => {
		expect(k([skill(1, { content: 7 }), skill(2), prompt()])).toBe(1);
		expect(k([skill(1, { content: "" }), skill(2), prompt()])).toBe(1);
	});

	test("an excludeFromContext row is not prepared from 19.0.0 and counts as a sent row before it", () => {
		// From 19.0.0 the host leaves such a custom row out; older hosts send it
		// like any other custom row. An unreadable version is a current host.
		const at = (version: string | undefined, messages: unknown[]) =>
			preparePiDispatch(
				messages,
				{ provider: "test", id: "test", ...codex },
				true,
				undefined,
				version,
			).structure as PiPreparedStructure;
		const leading = [
			skill(1, { excludeFromContext: true }),
			skill(2),
			prompt(),
		];
		expect(k(leading)).toBe(1);
		expect(at("19.0.0", leading).leadingSessionRows).toBe(1);
		expect(at("18.22.2", leading).leadingSessionRows).toBe(2);
		const messages = [
			skill(1),
			skill(2),
			skill(3, { excludeFromContext: true }),
			prompt(),
		];
		const omitted = [
			instructions(),
			dev("skill body 1"),
			dev("skill body 2"),
			user("task"),
		];
		const sent = [
			instructions(),
			dev("skill body 1"),
			dev("skill body 2"),
			dev("skill body 3"),
			user("task"),
		];
		// A leading row added or lost cannot be told from an instruction item
		// (see piLeadingSessionStart), so only the admitted shapes are asserted
		// here; pi-dispatch-omp-custom-rows.test.ts checks positioned rows.
		for (const version of [undefined, "19.0.0", "19.4.3"]) {
			const plan = at(version, messages);
			expect(plan.leadingSessionRows).toBe(2);
			expect(check(omitted, plan)).toBeUndefined();
		}
		for (const version of ["18.2.6", "18.22.2"]) {
			const plan = at(version, messages);
			expect(plan.leadingSessionRows).toBe(3);
			expect(check(sent, plan)).toBeUndefined();
		}
	});

	test("an irc:incoming row ends the count, and the rows from it on are compared as on the base", () => {
		// 18.18.9 and later send it as user; earlier hosts send it as developer.
		expect(k([skill(1, { customType: "irc:incoming" }), prompt()])).toBe(0);
		const plan = prepare([
			skill(1),
			skill(2),
			skill(3, { customType: "irc:incoming" }),
			prompt(),
		]);
		expect(plan.leadingSessionRows).toBe(2);
		expect(
			check(
				[
					instructions(),
					dev("skill body 1"),
					dev("skill body 2"),
					user("skill body 3"),
					user("task"),
				],
				plan,
			),
		).toBeUndefined();
	});

	test("nothing is expected when every row carries the flag, so the host's appended user copy keeps the base verdict", () => {
		expect(k([skill(1), mention])).toBe(0);
		const plan = prepare([skill(1)]);
		expect(plan.leadingSessionRows).toBeUndefined();
		// With only developer items the Codex transformer appends a user item
		// that copies the last instruction. No leading row is expected here, so
		// both developer items are read as instructions, and the appended copy
		// is matched with the one prepared row.
		expect(
			check([instructions(), dev("skill body 1"), user("skill body 1")], plan),
		).toBeUndefined();
	});

	test("a user row first, such as the history head, expects nothing", () => {
		expect(k([prompt("head", 0), ...skills, prompt(), mention])).toBe(0);
	});

	test("lanes that send these rows as user expect nothing", () => {
		for (const api of [
			"openai-responses",
			"azure-openai-responses",
			"openai-completions",
			"anthropic-messages",
			"ollama-chat",
		]) {
			expect(piKeepsDeveloperSessionRows(api)).toBe(false);
			expect(k([...skills, prompt(), mention], { api })).toBe(0);
		}
		expect(piKeepsDeveloperSessionRows("openai-codex-responses")).toBe(true);
		expect(piLeadingSessionRows("openai-responses", [skill(1), prompt()])).toBe(
			0,
		);
	});
});

describe("Codex child whose session rows lead the request", () => {
	test("accepted with one leading instruction item (19.4.3 child shape)", () => {
		expect(
			check(
				[instructions(), ...wireSkills, user("task"), wireFile],
				childPlan(),
			),
		).toBeUndefined();
	});

	test("accepted without an instruction item in front", () => {
		expect(
			check([...wireSkills, user("task"), wireFile], childPlan()),
		).toBeUndefined();
	});

	test("accepted with two leading instruction items (systemPrompt[1:] as developer items)", () => {
		expect(
			check(
				[
					instructions(),
					instructions("more instructions"),
					...wireSkills,
					user("task"),
					wireFile,
				],
				childPlan(),
			),
		).toBeUndefined();
	});

	test("the leading session rows are compared, not ignored: a later difference still refuses", () => {
		expect(
			check(
				[instructions(), ...wireSkills, user("task"), wireFile, user("added")],
				childPlan(),
			),
		).toContain("row=8 expectedRows=8 actualRows=9");
	});

	test("one skill missing with an instruction item in front is accepted: role-only rows cannot tell the instruction from a skill", () => {
		expect(
			check(
				[instructions(), ...wireSkills.slice(1), user("task"), wireFile],
				childPlan(),
			),
		).toBeUndefined();
	});

	test("one skill missing with no instruction item in front is refused", () => {
		expect(
			check([...wireSkills.slice(1), user("task"), wireFile], childPlan()),
		).toContain("row=2 expectedRows=8 actualRows=2");
	});

	test("an extra developer item among the skills is accepted: it is taken for an instruction", () => {
		expect(
			check(
				[
					instructions(),
					...wireSkills.slice(0, 3),
					dev("extra"),
					...wireSkills.slice(3),
					user("task"),
					wireFile,
				],
				childPlan(),
			),
		).toBeUndefined();
	});

	test("the user item in front of the skills is accepted as on the base: nothing lines up and the earlier reader decides", () => {
		expect(
			check(
				[instructions(), user("task"), ...wireSkills, wireFile],
				childPlan(),
			),
		).toBeUndefined();
	});

	test("a system item among the last k refuses by the count", () => {
		expect(
			check(
				[
					instructions(),
					...wireSkills.slice(0, 3),
					{ role: "system", content: "system" },
					...wireSkills.slice(3),
					user("task"),
					wireFile,
				],
				childPlan(),
			),
		).toContain("row=2 expectedRows=8 actualRows=2");
	});
});

describe("dropped content that is back stays refused with leading session rows", () => {
	const session = (assistant: unknown) => [
		...skills,
		prompt(),
		assistant,
		prompt("next", 30),
	];
	const assistant = (content: unknown[]) => ({
		role: "assistant",
		api: codex.api,
		provider: codex.provider,
		model: codex.id,
		stopReason: "stop",
		timestamp: 25,
		content,
	});

	test("an assistant text that was dropped and is back", () => {
		const plan = prepare(
			session(assistant([{ type: "text", text: "[dropped]" }])),
		);
		expect(plan.leadingSessionRows).toBe(6);
		const head = [instructions(), ...wireSkills, user("task")];
		expect(
			check([...head, assistantItem("[dropped]"), user("next")], plan),
		).toBeUndefined();
		expect(
			check(
				[...head, assistantItem("the original answer"), user("next")],
				plan,
			),
		).toContain("comparison=assistant text");
	});

	test("a tool call and result that were dropped and are back", () => {
		const plan = prepare(session(assistant([{ type: "text", text: "done" }])));
		expect(plan.leadingSessionRows).toBe(6);
		const head = [instructions(), ...wireSkills, user("task")];
		expect(
			check([...head, assistantItem("done"), user("next")], plan),
		).toBeUndefined();
		const refused = check(
			[
				...head,
				{
					type: "function_call",
					call_id: "call_1",
					name: "read",
					arguments: "{}",
				},
				{ type: "function_call_output", call_id: "call_1", output: "result" },
				assistantItem("done"),
				user("next"),
			],
			plan,
		);
		expect(refused).toBeDefined();
		expect(refused).toContain("row=7 ");
	});
});

describe("leading rows diagnostic", () => {
	const issue = (line: string) =>
		new IssuePrivacy({}).logLine(`[2026-12-04T10:00:00.000Z] ${line}`);

	test("aligned: a later mismatch names the counted rows and real wire roles", () => {
		const { lines } = logged(
			[instructions(), ...wireSkills, user("task"), wireFile, user("added")],
			childPlan(),
		);
		expect(lines).toHaveLength(2);
		const line =
			"dispatch leading rows: row=8 leadingInstructions=1 leadingSessionRows=6 leadingAligned=yes actualPrevious wireRole=developer actualCurrent wireRole=user actualNext wireRole=missing";
		expect(lines[1]).toBe(`[magic-context][pi] ERROR ${line}`);
		expect(issue(lines[1])).toContain(line);
	});

	test("not aligned: one skill missing with no instruction item in front (the reported shape)", () => {
		const { mismatch, lines } = logged(
			[...wireSkills.slice(1), user("task"), wireFile],
			childPlan(),
		);
		expect(mismatch).toContain("expectedRows=8 actualRows=2");
		const line =
			"dispatch leading rows: row=2 leadingInstructions=5 leadingSessionRows=6 leadingAligned=no actualPrevious wireRole=developer actualCurrent wireRole=missing actualNext wireRole=missing";
		expect(lines[1]).toBe(`[magic-context][pi] ERROR ${line}`);
		expect(issue(lines[1])).toContain(line);
	});

	test("no rows expected, but a positioned developer item is printed", () => {
		const plan = prepare([prompt("head", 0), ...skills, prompt(), mention]);
		expect(plan.leadingSessionRows).toBeUndefined();
		const { lines } = logged(
			[
				instructions(),
				user("head"),
				...wireSkills,
				user("task"),
				wireFile,
				user("added"),
			],
			plan,
		);
		const line =
			"dispatch leading rows: row=9 leadingInstructions=1 leadingSessionRows=0 leadingAligned=none actualPrevious wireRole=developer actualCurrent wireRole=user actualNext wireRole=missing";
		expect(lines[1]).toBe(`[magic-context][pi] ERROR ${line}`);
		expect(issue(lines[1])).toContain(line);
	});

	test("an ordinary refusal with no rows expected logs only the refusal line", () => {
		const plan = prepare([prompt()]);
		const { lines } = logged(
			[instructions(), user("task"), user("added")],
			plan,
		);
		expect(lines).toHaveLength(1);
		expect(lines[0]).toContain("dispatch structure refused: row=1 ");
	});

	test("Gemini's model role is the assistant, not a different wire role", () => {
		const plan = prepare([prompt()], { api: "google-generative-ai" });
		const payload = {
			contents: [
				{ role: "user", parts: [{ text: "task" }] },
				{ role: "model", parts: [{ text: "answer" }] },
			],
		};
		const mismatch = piPreparedStructureMismatch(payload, plan) ?? "";
		expect(mismatch).toContain("row=1 expectedRows=1 actualRows=2");
		const lines: string[] = [];
		logPiDispatchMismatch(payload, plan, mismatch, (line) => lines.push(line));
		expect(lines).toHaveLength(1);
	});
});
