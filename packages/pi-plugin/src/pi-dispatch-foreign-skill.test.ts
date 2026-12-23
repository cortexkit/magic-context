import { afterAll, describe, expect, test } from "bun:test";
import {
	CUSTOM_HOST_APIS,
	type CustomHostModel,
	customHostModel,
	customHosts,
	restoreOmpCustomHostEnvironment,
} from "./__tests__/omp-custom-host";
import { piCheckPreparedDispatch } from "./pi-dispatch-acceptance";
import {
	piForeignEvidence,
	piProtectPreparedRows,
} from "./pi-dispatch-foreign";
import { preparePiDispatch } from "./pi-dispatch-structure";

// Another extension can add a user row after Magic Context's pass. The request
// check then tells the added row from the prepared ones by their texts, so it
// has to know the text Oh My Pi gives a skill prompt it wraps or rebuilds.

afterAll(restoreOmpCustomHostEnvironment);

type Message = Record<string, unknown>;
const host = customHosts[2];
const FOREIGN = "Superpowers bootstrap: use your skills. Not session history.";
const chip = { type: "image", n: 1, ref: 1 };
const skill = (content: string, details?: Message): Message => ({
	role: "custom",
	customType: "skill-prompt",
	content,
	details,
	display: true,
	attribution: "user",
});
// Longer than all rows the check lets another extension add together.
const LONG = "A line of a long skill.\n".repeat(2000);
const prompts: Record<string, Message> = {
	"long and plain": skill(LONG),
	"long and steered": skill(LONG, { steering: true }),
	"long with rich arguments": skill(LONG, {
		argsRichText: ["look at ", chip, " closely"],
	}),
	"long, steered, with rich arguments": skill(LONG, {
		steering: true,
		argsRichText: ["look at ", chip, " closely"],
	}),
	"with a long rich body": skill("", { bodyRichText: [LONG, chip] }),
	plain: skill("the skill's body\n"),
	steered: skill("the skill's body\n", { steering: true }),
	"steered with layout": skill("\n\nthe skill's\n\n\nbody  \n\n", {
		steering: true,
	}),
	"with rich arguments": skill("the skill's body\n", {
		argsRichText: ["look at ", chip, " closely"],
	}),
	"steered with rich arguments": skill("the skill's body\n", {
		steering: true,
		argsRichText: ["look at ", chip, " closely"],
	}),
	"with a rich body": skill("", { bodyRichText: ["a body ", chip] }),
	"with plain parts only": skill("the skill's body\n", {
		argsRichText: ["look at ", { type: "md", data: "this" }],
	}),
};

const check = async (
	model: CustomHostModel,
	history: Message[],
	sent: Message[],
	version: string = host.version,
) => {
	const stamp = (messages: Message[]) =>
		messages.map((message, index) => ({ ...message, timestamp: index + 1 }));
	const messages = stamp(history);
	const { structure } = preparePiDispatch(
		messages,
		model as never,
		true,
		undefined,
		version,
	);
	const evidence = piForeignEvidence(
		messages.map((message, index) => ({
			...(message.role === "custom"
				? { ...message, type: "custom_message" }
				: { type: "message", message }),
			id: `e${index}`,
		})),
		messages,
	);
	piProtectPreparedRows(evidence, messages, structure);
	return piCheckPreparedDispatch(
		await host.send(stamp(sent), model),
		structure,
		evidence,
	);
};

describe("a row another extension added beside a skill prompt", () => {
	for (const api of CUSTOM_HOST_APIS.filter(
		(api) => host.supports(api) && api !== "kiro-api",
	))
		for (const [name, prompt] of Object.entries(prompts))
			test(`${api}: ${name}`, async () => {
				const model = customHostModel(api);
				const user = (content: string) => ({ role: "user", content });
				const answer = {
					role: "assistant",
					api,
					provider: model.provider,
					model: model.id,
					stopReason: "stop",
					usage: {},
					content: [{ type: "text", text: "answer" }],
				};
				const foreign = user(FOREIGN);
				const refused: string[] = [];
				for (const [place, before, after] of [
					["end", [user("§1§ prompt"), answer], []],
					["middle", [user("§1§ prompt"), answer], [answer, user("§4§ next")]],
					[
						"middle, untagged",
						[user("prompt"), answer],
						[answer, user("next")],
					],
				] as const)
					for (const [side, rows] of Object.entries({
						behind: [prompt, foreign],
						"in front": [foreign, prompt],
						"on both sides": [foreign, prompt, user(`${FOREIGN} Twice.`)],
					})) {
						const { mismatch, foreign: found } = await check(
							model,
							[...before, prompt, ...after],
							[...before, ...rows, ...after],
						);
						if (mismatch || found?.count !== rows.length - 1)
							refused.push(`${place}, ${side}: ${mismatch}`);
					}
				expect(refused).toEqual([]);
			});

	test("a long skill prompt that was changed is still refused", async () => {
		const model = customHostModel("openai-responses");
		const before = { role: "user", content: "§1§ prompt" };
		const foreign = { role: "user", content: FOREIGN };
		for (const [name, prompt] of Object.entries(prompts)) {
			if (!name.includes("long")) continue;
			const changed = JSON.parse(
				JSON.stringify(prompt).replace("A line", "Another line"),
			);
			const { mismatch } = await check(
				model,
				[before, prompt],
				[before, changed, foreign],
			);
			expect(mismatch).toContain("reason=ambiguous-rewrite");
		}
	});

	test("a copy of the skill prompt's row is session content, not an added row", async () => {
		const model = customHostModel("openai-responses");
		const before = { role: "user", content: "§1§ prompt" };
		for (const name of ["steered with layout", "with plain parts only"]) {
			const prompt = prompts[name];
			const { mismatch } = await check(
				model,
				[before, prompt],
				[before, prompt, prompt],
			);
			expect(mismatch).toContain("reason=session-content");
		}
	});
});
