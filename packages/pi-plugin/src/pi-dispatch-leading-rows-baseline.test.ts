import { afterAll, expect, test } from "bun:test";
import { writeFileSync } from "node:fs";
import { logPiDispatchMismatch } from "./pi-dispatch-diagnostic";
import {
	type PiPreparedStructure,
	piPreparedStructureMismatch,
	preparePiDispatch,
} from "./pi-dispatch-structure";

// Requests whose prepared side expects no leading session rows. Their verdicts
// and refusal lines must not change when leading developer rows are modeled.
// This file uses only exports that existed before that change, so the same
// file runs against the earlier sources; MC_LEADING_TABLE_OUT collects each
// verdict and log line for a byte comparison of the two runs.

const custom = (text: string, extra: Record<string, unknown> = {}) => ({
	role: "custom",
	customType: "skill-prompt",
	content: text,
	display: false,
	timestamp: 1,
	...extra,
});
const prompt = (text: string) => ({
	role: "user",
	content: [{ type: "text", text }],
	timestamp: 2,
});
const mention = {
	role: "fileMention",
	files: [{ path: "payload.txt", content: "file body" }],
	timestamp: 3,
};
const dev = (text: string) => ({
	role: "developer",
	content: [{ type: "input_text", text }],
});
const user = (text: string) => ({
	role: "user",
	content: [{ type: "input_text", text }],
});
const skills = [1, 2, 3].map((index) => custom(`skill ${index}`));
const wireSkills = [1, 2, 3].map((index) => dev(`skill ${index}`));
const file = dev('<file path="payload.txt">\nfile body\n</file>');
const head = [prompt("head one"), prompt("head two")];
const wireHead = [user("head one"), user("head two")];

type Row = {
	name: string;
	api: string;
	messages: unknown[];
	payload: unknown;
	accepted: boolean;
};
const rows: Row[] = [
	{
		name: "codex main session with history head, skills and mention",
		api: "openai-codex-responses",
		messages: [...head, ...skills, prompt("task"), mention],
		payload: {
			input: [dev("base"), ...wireHead, ...wireSkills, user("task"), file],
		},
		accepted: true,
	},
	{
		name: "codex main session with a skill missing",
		api: "openai-codex-responses",
		messages: [...head, ...skills, prompt("task"), mention],
		payload: {
			input: [
				dev("base"),
				...wireHead,
				...wireSkills.slice(1),
				user("task"),
				file,
			],
		},
		accepted: false,
	},
	{
		name: "codex main session with an added trailing user item",
		api: "openai-codex-responses",
		messages: [...head, ...skills, prompt("task"), mention],
		payload: {
			input: [
				dev("base"),
				...wireHead,
				...wireSkills,
				user("task"),
				file,
				user("added"),
			],
		},
		accepted: false,
	},
	{
		name: "codex user-first session with an added trailing user item",
		api: "openai-codex-responses",
		messages: [prompt("task")],
		payload: { input: [dev("base"), user("task"), user("added")] },
		accepted: false,
	},
	{
		name: "codex irc:incoming row at the head",
		api: "openai-codex-responses",
		messages: [custom("irc", { customType: "irc:incoming" }), prompt("task")],
		payload: { input: [dev("base"), user("irc"), user("task")] },
		accepted: true,
	},
	{
		// The host leaves the row out from 19.0.0, and an unreadable version is
		// a current host, so the prepared side leaves it out too.
		name: "codex excludeFromContext row at the head, omitted by the host",
		api: "openai-codex-responses",
		messages: [custom("hidden", { excludeFromContext: true }), prompt("task")],
		payload: { input: [dev("base"), user("task")] },
		accepted: true,
	},
	{
		name: "codex all-developer request with the host's appended user copy",
		api: "openai-codex-responses",
		messages: [custom("skill 1")],
		payload: { input: [dev("base"), dev("skill 1"), user("skill 1")] },
		accepted: true,
	},
	{
		name: "plain responses child with a developer system prompt",
		api: "openai-responses",
		messages: [custom("skill 1"), prompt("task")],
		payload: { input: [dev("system"), user("skill 1"), user("task")] },
		accepted: true,
	},
	{
		name: "azure responses child with a developer system prompt",
		api: "azure-openai-responses",
		messages: [custom("skill 1"), prompt("task")],
		payload: { input: [dev("system"), user("skill 1"), user("task")] },
		accepted: true,
	},
	{
		name: "chat completions child with a developer system prompt",
		api: "openai-completions",
		messages: [custom("skill 1"), prompt("task")],
		payload: {
			messages: [
				{ role: "developer", content: "system" },
				{ role: "user", content: [{ type: "text", text: "skill 1" }] },
				{ role: "user", content: "task" },
			],
		},
		accepted: true,
	},
	{
		name: "chat completions child with an added trailing user message",
		api: "openai-completions",
		messages: [custom("skill 1"), prompt("task")],
		payload: {
			messages: [
				{ role: "developer", content: "system" },
				{ role: "user", content: [{ type: "text", text: "skill 1" }] },
				{ role: "user", content: "task" },
				{ role: "user", content: "added" },
			],
		},
		accepted: false,
	},
	{
		name: "anthropic request with an added trailing user message",
		api: "anthropic-messages",
		messages: [prompt("task")],
		payload: {
			system: [{ type: "text", text: "system" }],
			max_tokens: 10,
			messages: [
				{ role: "user", content: "task" },
				{ role: "user", content: "added" },
			],
		},
		accepted: false,
	},
];

const results: Record<string, { mismatch?: string; lines: string[] }> = {};
afterAll(() => {
	const out = process.env.MC_LEADING_TABLE_OUT;
	if (out) writeFileSync(out, `${JSON.stringify(results, null, "\t")}\n`);
});

for (const row of rows)
	test(`no leading session rows: ${row.name}`, () => {
		const structure = preparePiDispatch(
			row.messages,
			{ api: row.api, provider: "test", id: "test" },
			true,
		).structure as PiPreparedStructure;
		expect(structure).toBeDefined();
		expect(
			(structure as { leadingSessionRows?: number }).leadingSessionRows,
		).toBeUndefined();
		const mismatch = piPreparedStructureMismatch(row.payload, structure);
		const lines: string[] = [];
		if (mismatch)
			logPiDispatchMismatch(row.payload, structure, mismatch, (line) =>
				lines.push(line),
			);
		results[row.name] = { mismatch, lines };
		expect(mismatch === undefined).toBe(row.accepted);
		if (mismatch)
			expect(lines[0]).toStartWith(
				"[magic-context][pi] ERROR dispatch structure refused: ",
			);
	});
