import { expect, test } from "bun:test";
import { LIFTED_ROWS, items, V } from "./__tests__/lifted-reasoning-rows";
import {
	responsesModel,
	signedHistory,
} from "./__tests__/responses-signed-history";
import { piResponsesAssistantTexts } from "./pi-dispatch-responses-history";
import {
	piPreparedStructure,
	piPreparedStructureMismatch,
} from "./pi-dispatch-structure";
import { labelPiNativeResponse } from "./pi-responses-labels";

const replay = (message: ReturnType<typeof signedHistory>) =>
	(labelPiNativeResponse(message) ?? message) as typeof message;

test("only leading numbers change, and citation offsets follow their text across parts", () => {
	const message = signedHistory();
	const item = message.providerPayload.items[0];
	const reasoning = {
		type: "reasoning",
		id: "rs_old",
		encrypted_content: "opaque",
		summary: [],
	};
	message.providerPayload.items.unshift(reasoning as never);
	message.content[0].text = "§2§ Link §9§ inside.";
	item.content = [
		{ type: "output_text", text: "§42", annotations: [] },
		{
			type: "output_text",
			text: "§ §43§ Link",
			annotations: [
				{
					type: "url_citation",
					url: "https://example.test/",
					start_index: 7,
					end_index: 11,
				} as never,
			],
		},
		{ type: "output_text", text: " §9§ inside.", annotations: [] },
	];
	const before = structuredClone(message);
	const edited = replay(message);
	const expected = structuredClone(before);
	const [first, second] = expected.providerPayload.items[1].content;
	first.text = "§2§ ";
	second.text = "Link";
	Object.assign(second.annotations[0], { start_index: 0, end_index: 4 });
	expect(edited).toEqual(expected);
	expect(message).toEqual(before);
	expect(edited.providerPayload.items[0]).toBe(reasoning);
	expect(labelPiNativeResponse(edited)).toBeUndefined();
});

test("each signed block labels its own item and an unlabelled sibling is unchanged", () => {
	const message = signedHistory("First", "msg_first");
	for (const sibling of [
		signedHistory("§42§ Middle", "msg_middle"),
		signedHistory("Last", "msg_last"),
	]) {
		message.content.push(...sibling.content);
		message.providerPayload.items.push(...sibling.providerPayload.items);
	}
	message.content[0].text = "§2§ First";
	message.content[1].text = "Middle";
	message.content[2].text = "§4§ Last";
	const edited = replay(message);
	expect(
		edited.providerPayload.items.map((item) => item.content[0].text),
	).toEqual(["§2§ First", "§42§ Middle", "§4§ Last"]);
	expect(edited.providerPayload.items[1]).toBe(
		message.providerPayload.items[1],
	);
});

test.each([
	"body",
	"id",
	"phase",
	"ambiguous",
	"repeated item",
	"bad signature",
])("does not label a doubtful binding: %s", (kind) => {
	const message = signedHistory();
	message.content[0].text = "§2§ Hello";
	if (kind === "body") message.content[0].text += " changed";
	if (kind === "id") message.providerPayload.items[0].id = "wrong";
	if (kind === "phase") message.providerPayload.items[0].phase = "commentary";
	if (kind === "ambiguous") message.content.push({ ...message.content[0] });
	if (kind === "repeated item")
		message.providerPayload.items.push({ ...message.providerPayload.items[0] });
	if (kind === "bad signature") message.content[0].textSignature = "";
	expect(labelPiNativeResponse(message)).toBeUndefined();
});

test("a placeholder for removed text gets no number", () => {
	const message = signedHistory("[dropped §2§]");
	message.content[0].text = "§2§ [dropped §2§]";
	expect(labelPiNativeResponse(message)).toBeUndefined();
});

test("an item that two numbered blocks share keeps its text", () => {
	const row = LIFTED_ROWS.find((r) => r.name === "two spans separated by text");
	const numbered = (numbers: number[]) => ({
		...signedHistory(),
		content: structuredClone(row?.content ?? []).map((block) => {
			const { type, text } = block as { type: string; text?: string };
			return type === "text"
				? { ...(block as object), text: `§${numbers.shift()}§ ${text}` }
				: block;
		}),
		providerPayload: {
			type: "openaiResponsesHistory",
			provider: responsesModel.provider,
			dt: true,
			items: items(row?.item ?? ""),
		},
	});
	expect(JSON.stringify(labelPiNativeResponse(numbered([3, 3])))).toContain(
		`"text":${JSON.stringify(`§3§ ${row?.item}`)}`,
	);
	expect(row?.item).toEndWith(V);
	expect(labelPiNativeResponse(numbered([3, 4]))).toBeUndefined();
});

test("unsigned blocks bind by order only after all text slots agree", () => {
	const message = signedHistory();
	const second = signedHistory("§77§ Bye", "msg_other");
	message.content.push(second.content[0]);
	message.providerPayload.items.push(second.providerPayload.items[0]);
	for (const [index, block] of message.content.entries()) {
		Reflect.deleteProperty(block, "textSignature");
		block.text = index === 0 ? "§2§ Hello" : "§3§ Bye";
	}
	const edited = replay(message);
	const plan = piPreparedStructure([edited], responsesModel, "omp");
	expect(
		piPreparedStructureMismatch({ input: edited.providerPayload.items }, plan),
	).toBeUndefined();
	expect(
		edited.providerPayload.items.map((item) => item.content[0].text),
	).toEqual(["§2§ Hello", "§3§ Bye"]);
	message.providerPayload.items.reverse();
	expect(labelPiNativeResponse(message)).toBeUndefined();
});

test("only Oh My Pi can bind an added native prefix before an already labelled body", () => {
	const message = signedHistory("§2§ §2§ literal example");
	message.content[0].text = "§2§ literal example";
	const wire = { input: message.providerPayload.items };
	expect(
		piPreparedStructureMismatch(
			wire,
			piPreparedStructure([message], responsesModel, "pi"),
		),
	).toContain("comparison=assistant text");
	expect(piResponsesAssistantTexts(message, responsesModel)).toEqual([
		'["§2§ literal example","final_answer"]',
	]);
});
