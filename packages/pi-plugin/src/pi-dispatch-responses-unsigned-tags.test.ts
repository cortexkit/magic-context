import { expect, test } from "bun:test";
import {
	responsesModel,
	signedHistory,
} from "./__tests__/responses-signed-history";
import {
	piPreparedStructure,
	piPreparedStructureMismatch,
} from "./pi-dispatch-structure";

// The wire defaults to the prepared message's own native items, which is what
// Oh My Pi's warm native replay sends.
function mismatch(
	messages: unknown[],
	input = (messages[0] as ReturnType<typeof signedHistory>).providerPayload
		.items,
) {
	return piPreparedStructureMismatch(
		{ input },
		piPreparedStructure(messages, responsesModel, "omp"),
	);
}

function strippedUnsigned() {
	const message = signedHistory("Hello");
	Reflect.deleteProperty(message.content[0], "textSignature");
	return [message];
}

test("clean unsigned phased native text compares exactly, but the copied ordinal does not", () => {
	const messages = strippedUnsigned();
	expect(messages[0].content[0]).not.toHaveProperty("textSignature");
	expect(messages[0].providerPayload.items[0].content[0].text).toBe("Hello");
	expect(mismatch(messages)).toBeUndefined();
	const restored = JSON.parse(JSON.stringify(messages));
	expect(mismatch(restored)).toBeUndefined();
	// The pass decided the native bytes; a request still carrying the stored
	// "§42§ Hello" was not prepared by it.
	expect(mismatch(messages, signedHistory().providerPayload.items)).toContain(
		"comparison=assistant text",
	);
});

test.each([
	"See  433 BGB.",
	"See § 433 BGB.",
])("Oh My Pi admits native replay of a reply stored as %s", (stored) => {
	const message = signedHistory("§42§ See § 433 BGB.");
	message.content[0].text = stored;
	Reflect.deleteProperty(message.content[0], "textSignature");
	// Some host versions keep the raw native item instead of editing it
	// when the save hook changes the typed block.
	const restored = structuredClone(message);
	expect(mismatch([restored])).toBeUndefined();
	const synced = structuredClone(message);
	synced.providerPayload.items[0].content[0].text = stored;
	expect(mismatch([synced])).toBeUndefined();
	restored.content[0].text += " Different text.";
	expect(mismatch([restored])).toContain("comparison=assistant text");
});

test.each([
	"See  433 BGB.",
	"See § 433 BGB.",
])("Pi admits an exact request for a reply stored as %s", (stored) => {
	const { providerPayload, ...message } = signedHistory(stored);
	expect(
		piPreparedStructureMismatch(
			{ input: providerPayload.items },
			piPreparedStructure([message], responsesModel, "pi"),
		),
	).toBeUndefined();
});

test.each([
	"block body",
	"wire phase",
	"wire text",
	"unowned sibling text",
])("an unsigned block is refused when the %s differs", (kind) => {
	const messages = strippedUnsigned();
	const replay = messages[0];
	let input: unknown[] = replay.providerPayload.items;
	if (kind === "block body") replay.content[0].text = "Different body";
	if (kind === "wire phase" || kind === "wire text") {
		input = structuredClone(input);
		const item = input[0] as (typeof replay.providerPayload.items)[0];
		if (kind === "wire phase") item.phase = "commentary";
		else item.content[0].text = "Different body";
	}
	if (kind === "unowned sibling text") {
		const sibling = signedHistory("Another", "msg_other");
		Reflect.deleteProperty(sibling.content[0], "textSignature");
		sibling.providerPayload.items[0].content[0].text = "Other";
		replay.content.push(sibling.content[0]);
		replay.providerPayload.items.push(sibling.providerPayload.items[0]);
	}
	expect(mismatch(messages, input)).toContain("comparison=assistant text");
});

test.each([
	"same new body on both sides",
	"different item id",
	"different item phase",
	"unowned sibling with matching text",
])("an unsigned block whose native item replays it exactly is admitted: %s", (kind) => {
	const messages = strippedUnsigned();
	const replay = messages[0];
	const native = replay.providerPayload.items[0];
	if (kind === "same new body on both sides") {
		replay.content[0].text = "Different body";
		native.content[0].text = "Different body";
	}
	// An unsigned block names no item id or phase, and the dispatch check
	// compares a replayed message by its text and phase only, so the stored
	// item's own id and phase are what the wire must carry.
	if (kind === "different item id") native.id = "msg_other";
	if (kind === "different item phase") native.phase = "commentary";
	if (kind === "unowned sibling with matching text") {
		const sibling = signedHistory("Another", "msg_other");
		Reflect.deleteProperty(sibling.content[0], "textSignature");
		replay.content.push(sibling.content[0]);
		replay.providerPayload.items.push(sibling.providerPayload.items[0]);
	}
	expect(mismatch(messages)).toBeUndefined();
});
