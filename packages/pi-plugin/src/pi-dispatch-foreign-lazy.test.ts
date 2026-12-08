import { expect, test } from "bun:test";
import { piCheckPreparedDispatch } from "./pi-dispatch-acceptance";
import {
	createPiForeignSessionIndex,
	piForeignEvidence,
	piForeignEvidenceStats,
	piMaterializeForeignEvidence,
	piProtectPreparedRows,
} from "./pi-dispatch-foreign";
import { piPreparedStructure } from "./pi-dispatch-structure";

const model = { api: "anthropic-messages", provider: "test", id: "test" };
const prompt = { role: "user", content: "prompt", timestamp: 1 };
const managed = [{ ...prompt, content: "§1§ prompt" }];
const prepared = piPreparedStructure(managed, model);
const wire = (text: string) => ({
	system: "system",
	messages: [{ role: "user", content: text }, ...managed],
});

test("a failed complete-session accessor never assumes an empty first-turn branch", () => {
	const source = {
		getEntries: () => {
			throw new Error("session unavailable");
		},
		getBranch: () => [],
	};
	const evidence = piForeignEvidence(source, [prompt]);
	piProtectPreparedRows(evidence, managed, prepared);
	expect(
		piCheckPreparedDispatch(wire("foreign"), prepared, evidence).mismatch,
	).toContain("unreadable-branch");
});

test("argument identity threshold includes 64 characters and excludes 63", () => {
	for (const size of [63, 64]) {
		const body = "x".repeat(size);
		const prior = {
			role: "assistant",
			content: [
				{
					type: "toolCall",
					id: "write",
					name: "write",
					arguments: { content: body },
				},
			],
		};
		const entries = [{ type: "message", id: "prior", message: prior }];
		const evidence = piForeignEvidence({ getEntries: () => entries }, [prompt]);
		piProtectPreparedRows(evidence, managed, prepared);
		const result = piCheckPreparedDispatch(wire(body), prepared, evidence);
		if (size === 64)
			expect(result.mismatch).toContain(
				"foreign rule=3 reason=session-content count=0",
			);
		else expect(result.mismatch).toBeUndefined();
	}
});

const unattributed =
	"a message in the request is identical to session content at another position; this check cannot tell what added it";
test.each([
	0, 1,
])("session-content refusal stays neutral with %i other candidate rows", (count) => {
	const prior = { ...prompt, content: "previous session message" };
	const evidence = piForeignEvidence(
		{ getEntries: () => [{ type: "message", id: "prior", message: prior }] },
		[prompt],
	);
	piProtectPreparedRows(evidence, managed, prepared);
	const payload = wire(prior.content);
	if (count) payload.messages.unshift({ role: "user", content: "added row" });
	const refusal = piCheckPreparedDispatch(payload, prepared, evidence).mismatch;
	expect(refusal).toContain(
		`foreign rule=3 reason=session-content count=${count} chars=${count * "added row".length};`,
	);
	expect(refusal).toContain(unattributed);
	expect(refusal).not.toContain("another extension");
});

test("the other candidate row is accepted without the matching session row", () => {
	const prior = { ...prompt, content: "previous session message" };
	const evidence = piForeignEvidence(
		{ getEntries: () => [{ type: "message", id: "prior", message: prior }] },
		[prompt],
	);
	piProtectPreparedRows(evidence, managed, prepared);
	const result = piCheckPreparedDispatch(wire("added row"), prepared, evidence);
	expect(result.mismatch).toBeUndefined();
	expect(result.foreign?.count).toBe(1);
	expect(result.foreign?.chars).toBe(9);
});

test("unknown message roles fail closed even when they were cut from the prepared turn", () => {
	const source = {
		getEntries: () => [
			{
				type: "message",
				id: "unknown",
				message: { role: "futureRole", data: "unknown context" },
			},
		],
	};
	const evidence = piForeignEvidence(source, [prompt]);
	piProtectPreparedRows(evidence, managed, prepared);
	expect(
		piCheckPreparedDispatch(wire("foreign"), prepared, evidence).mismatch,
	).toContain("unreadable-branch");
});

test("additional blocks in a kept tagged row remain the existing comparator's decision", () => {
	const source = {
		getEntries: () => [{ type: "message", id: "entry", message: prompt }],
	};
	const evidence = piForeignEvidence(source, [prompt]);
	piProtectPreparedRows(evidence, managed, prepared);
	const changed = {
		role: "user",
		content: [
			{ type: "text", text: "§1§ prompt" },
			{ type: "text", text: "later host text" },
		],
	};
	expect(
		piCheckPreparedDispatch(
			{ system: "system", messages: [changed] },
			prepared,
			evidence,
		).mismatch,
	).toBeUndefined();
	expect(
		piCheckPreparedDispatch(
			{
				system: "system",
				messages: [{ role: "user", content: "foreign" }, changed],
			},
			prepared,
			evidence,
		).mismatch,
	).toBeUndefined();
});

test("an exact generated control is an anchor, never an extra-row deletion candidate", () => {
	const control = { role: "user", content: "generated control", timestamp: 0 };
	const output = [control, ...managed];
	const structure = piPreparedStructure(output, model);
	const evidence = piForeignEvidence({ getEntries: () => [] }, [prompt]);
	piProtectPreparedRows(evidence, output, structure);
	const payload = {
		system: "system",
		messages: [
			control,
			{ role: "user", content: "generated control" },
			...managed,
		],
	};
	expect(
		piCheckPreparedDispatch(payload, structure, evidence).mismatch,
	).toContain("prepared-row");
});

test("entry-body replacement under a stable id is indexed incrementally", () => {
	const entry = {
		type: "message",
		id: "old",
		message: { role: "user", content: "before", timestamp: 0 },
	};
	const source = { getEntries: () => [entry] };
	const index = createPiForeignSessionIndex();
	for (const text of ["before", "after"]) {
		entry.message = { ...entry.message, content: text };
		const evidence = piForeignEvidence(source, [prompt], index);
		piProtectPreparedRows(evidence, managed, prepared);
		expect(
			piCheckPreparedDispatch(wire(text), prepared, evidence).mismatch,
		).toContain("session-content");
	}
});

const openToolWindow =
	"a message in the request sits inside an open tool exchange; this check cannot tell what added it";

test.each([
	{
		label: "equal-row",
		extraWire: [{ role: "user", content: "other" }],
	},
	{
		label: "fewer-row",
		extraWire: [],
	},
])("$label session-content mismatch classifies as rule=1 prepared-row and keeps session-match evidence", ({
	extraWire,
}) => {
	const prior = {
		...prompt,
		content: "previous session message",
		timestamp: 0,
	};
	const assistant = {
		role: "assistant",
		api: model.api,
		provider: model.provider,
		model: model.id,
		timestamp: 2,
		content: [{ type: "text", text: "expected reply" }],
		stopReason: "stop",
	};
	const output = [...managed, assistant];
	const structure = piPreparedStructure(output, model);
	const evidence = piForeignEvidence(
		{ getEntries: () => [{ type: "message", id: "prior", message: prior }] },
		[prompt],
	);
	piProtectPreparedRows(evidence, output, structure);
	const payload = {
		system: "system",
		messages: [{ role: "user", content: prior.content }, ...extraWire],
	};
	const refusal = piCheckPreparedDispatch(
		payload,
		structure,
		evidence,
	).mismatch;
	expect(refusal).toBeDefined();
	expect(refusal).toContain(
		`expectedRows=${output.length} actualRows=${payload.messages.length}`,
	);
	expect(refusal).toContain(
		"foreign rule=1 reason=prepared-row count=0 chars=0",
	);
	expect(refusal).toContain(unattributed);
	expect(refusal).not.toContain("session-content");
});

test.each([
	{ label: "equal-row", extraExpected: [] },
	{
		label: "fewer-row",
		extraExpected: [
			{
				role: "assistant",
				api: model.api,
				provider: model.provider,
				model: model.id,
				timestamp: 4,
				content: [{ type: "text", text: "follow-up" }],
				stopReason: "stop",
			},
		],
	},
])("$label tool-pair mismatch classifies as rule=1 prepared-row and keeps open-tool-window evidence", ({
	extraExpected,
}) => {
	const call = {
		role: "assistant",
		api: model.api,
		provider: model.provider,
		model: model.id,
		timestamp: 2,
		content: [
			{
				type: "toolCall",
				id: "call_1",
				name: "read",
				arguments: { path: "file" },
			},
		],
		stopReason: "toolUse",
	};
	const result = {
		role: "toolResult",
		toolCallId: "call_1",
		toolName: "read",
		content: [{ type: "text", text: "result" }],
		timestamp: 3,
	};
	const output = [...managed, call, result, ...extraExpected];
	const structure = piPreparedStructure(output, model);
	const evidence = piForeignEvidence({ getEntries: () => [] }, [
		prompt,
		call,
		result,
	]);
	piProtectPreparedRows(evidence, output, structure);
	const payload = {
		system: "system",
		messages: [
			...managed,
			{
				role: "assistant",
				content: [
					{
						type: "tool_use",
						id: "call_1",
						name: "read",
						input: { path: "file" },
					},
				],
			},
			{ role: "user", content: "plain user replacement" },
		],
	};
	const refusal = piCheckPreparedDispatch(
		payload,
		structure,
		evidence,
	).mismatch;
	expect(refusal).toBeDefined();
	expect(refusal).toContain(`expectedRows=${output.length} actualRows=3`);
	expect(refusal).toContain(
		"foreign rule=1 reason=prepared-row count=0 chars=0",
	);
	expect(refusal).toContain(openToolWindow);
	expect(refusal).not.toContain("tool-pair");
});
