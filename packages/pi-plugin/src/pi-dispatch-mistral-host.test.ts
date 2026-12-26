import { expect, test } from "bun:test";
import { createRequire } from "node:module";
import { customHostModel } from "./__tests__/omp-custom-host";
import {
	piPreparedStructure,
	piPreparedStructureMismatch,
} from "./pi-dispatch-structure";

const require = createRequire(import.meta.url);
const compat = { requiresMistralToolIds: true };
const model = customHostModel("openai-completions", {
	provider: "mistral",
	id: "mistral-large-latest",
	compat,
});

function history(later: string) {
	let timestamp = 0;
	const user = (content: string) => ({
		role: "user",
		content,
		timestamp: ++timestamp,
	});
	const turn = (...ids: string[]) => [
		{
			role: "assistant",
			api: "kiro-api",
			provider: "kiro",
			model: "claude-sonnet-4-6",
			stopReason: "toolUse",
			content: ids.map((id) => ({
				type: "toolCall",
				id,
				name: "read",
				arguments: { path: id },
			})),
			timestamp: ++timestamp,
		},
		...ids.map((id) => ({
			role: "toolResult",
			toolCallId: id,
			toolName: "read",
			content: [{ type: "text", text: `read ${id}` }],
			timestamp: ++timestamp,
		})),
	];
	return [
		user("Read both files"),
		...turn("toolu_bdrk_first", "toolu_bdrk_second"),
		user("Read another"),
		...turn(later),
		user("Summarize"),
	];
}

for (const [version, alias] of [
	["17.1.7", "171"],
	["18.22.2", "18222"],
	["19.8.14", "19814"],
]) {
	test(`${version}: Mistral replay renames Kiro calls that collide within and across turns`, async () => {
		const root = require
			.resolve(`omp-pi-ai-${alias}/package.json`)
			.slice(0, -12);
		const { convertMessages } = await import(
			`${root}src/providers/openai-completions.ts`
		);
		for (const [later, expected] of [
			["toolu_bdrk_third", "tooludup2"],
			["toolu_unique_fourth", "tooluuniq"],
		]) {
			const messages = history(later);
			const wire = convertMessages(model, { messages }, compat) as {
				role: string;
				tool_calls?: { id: string }[];
				tool_call_id?: string;
			}[];
			const ids = ["toolubdrk", "tooludup1", expected];
			expect(
				wire.flatMap((row) => row.tool_calls?.map((call) => call.id) ?? []),
			).toEqual(ids);
			expect(
				wire
					.filter((row) => row.role === "tool")
					.map((row) => row.tool_call_id),
			).toEqual(ids);
			const plan = piPreparedStructure(messages, model, "omp", version);
			expect(plan).toBeDefined();
			expect(
				piPreparedStructureMismatch({ messages: wire }, plan),
			).toBeUndefined();
		}
	});
}
