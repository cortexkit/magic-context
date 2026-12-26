import { afterEach, expect, test } from "bun:test";
import {
	readReplayEnvelope,
	updateReplayDocument,
} from "@magic-context/core/features/magic-context/storage-replay-document";
import { loadPersistedLkgSlot } from "@magic-context/core/hooks/magic-context/lkg-persist";
import { observePiComparison } from "./__tests__/dispatch-comparison-probe";
import {
	fixture,
	type Message,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import {
	responsesModel,
	signedHistory,
} from "./__tests__/responses-signed-history";
import { userMessage } from "./test-utils.test";

const cutoff = "piResponsesUnlabelledThroughTag";
const reply = "Reply that predates native labels";
const input = [
	userMessage("first prompt", 1) as unknown as Message,
	signedHistory(reply),
	userMessage("next prompt", 3) as unknown as Message,
];

afterEach(runCleanups);

type TextItem = {
	type: "message";
	role: string;
	content: { type: string; text: string }[];
};
function nativeItems(messages: Message[]) {
	return messages.flatMap(
		(message) =>
			(message.providerPayload as { items?: TextItem[] } | undefined)?.items ??
			[],
	);
}

function request(messages: Message[]) {
	return {
		input: messages.flatMap((message): TextItem[] => {
			if (message.role === "assistant") return nativeItems([message]);
			const content =
				typeof message.content === "string"
					? [{ type: "input_text", text: message.content }]
					: (message.content as { type: string; text: string }[]).map(
							(block) => ({ type: "input_text", text: block.text }),
						);
			return [{ type: "message", role: String(message.role), content }];
		}),
	};
}

async function upgraded(sessionId: string) {
	const f = fixture(sessionId, input, responsesModel, {}, true);
	await f.pass();
	updateReplayDocument(f.db, sessionId, (doc) => {
		doc.version = 2;
		doc[cutoff] = 100;
		return true;
	});
	const held = await f.pass();
	expect(f.permitted()).toBe(false);
	expect(nativeItems(held)[0].content[0].text).toBe(reply);
	return f;
}

test.each([
	"refused",
	"sent with a harmless difference",
] as const)("a rebuilt label policy survives a request %s by the dispatch check", async (outcome) => {
	const sessionId = `labels-${outcome}`;
	const f = await upgraded(sessionId);
	await f.flush();
	const rebuilt = await f.pass();
	expect(f.permitted()).toBe(true);
	expect(nativeItems(rebuilt)[0].content[0].text).toBe(`§2§ ${reply}`);
	expect(readReplayEnvelope(f.db, sessionId)[cutoff]).toBe(0);
	const saved = loadPersistedLkgSlot(f.db, sessionId)?.jsonPrefix;
	expect(saved).toBe(JSON.stringify(rebuilt));
	const payload = request(rebuilt);
	if (outcome === "refused") {
		const blocked = await f.emit("before_provider_request", {
			payload: { ...payload, previous_response_id: "foreign-response" },
		});
		expect(() => JSON.stringify(blocked)).toThrow("Magic Context");
	} else {
		const last = payload.input.pop();
		expect(last?.role).toBe("user");
		const compared = observePiComparison(() =>
			f.emit("before_provider_request", { payload }),
		);
		expect(compared.difference).toBeDefined();
		expect(await compared.result).toBeUndefined();
	}
	expect(readReplayEnvelope(f.db, sessionId)[cutoff]).toBe(0);
	await f.emit("agent_start", {});
	const retry = await f.pass();
	expect(f.permitted()).toBe(false);
	expect(JSON.stringify(nativeItems(retry))).toBe(
		JSON.stringify(nativeItems(rebuilt)),
	);
});

test.each([
	100,
	undefined,
])("a side turn does not publish an assistant label cutoff (stored: %s)", async (stored) => {
	const sessionId = `labels-side-${stored}`;
	const f = await upgraded(sessionId);
	if (stored === undefined)
		updateReplayDocument(f.db, sessionId, (doc) => {
			delete doc[cutoff];
			return true;
		});
	const before = loadPersistedLkgSlot(f.db, sessionId)?.jsonPrefix;
	const returned = await f.pass(90, [
		...input,
		{
			role: "developer",
			attribution: "agent",
			timestamp: 4,
			content:
				"<system-reminder>\nEphemeral side-channel turn; reuses current conversation context.\nTool catalog attached only to keep prompt cache warm; tools NOT available this turn.\nDo NOT emit tool calls; reply plain text only. Tool calls discarded without execution.\n</system-reminder>",
		},
		{ ...userMessage("a side question", 5), attribution: "agent" },
	]);
	expect(nativeItems(returned)[0].content[0].text).toBe(
		stored === undefined ? `§2§ ${reply}` : reply,
	);
	expect(readReplayEnvelope(f.db, sessionId)[cutoff]).toBe(stored);
	expect(loadPersistedLkgSlot(f.db, sessionId)?.jsonPrefix).toBe(before);
});

test("a failed cutoff write rolls back the prepared native request copy", async () => {
	const sessionId = "labels-transaction";
	const f = await upgraded(sessionId);
	const before = loadPersistedLkgSlot(f.db, sessionId)?.jsonPrefix;
	expect(nativeItems(JSON.parse(before ?? "[]"))[0].content[0].text).toBe(
		reply,
	);
	f.db.exec(`CREATE TRIGGER reject_label_cutoff BEFORE UPDATE OF trailing_blank_decisions ON session_meta
		WHEN json_extract(OLD.trailing_blank_decisions, '$.${cutoff}') = 100
		 AND json_extract(NEW.trailing_blank_decisions, '$.${cutoff}') = 0
		BEGIN SELECT RAISE(ABORT, 'fixture cutoff write failed'); END`);
	await f.flush();
	const prepared = await f.pass();
	expect(nativeItems(prepared)[0].content[0].text).toBe(`§2§ ${reply}`);
	expect(f.permitted()).toBe(true);
	expect(readReplayEnvelope(f.db, sessionId)[cutoff]).toBe(100);
	expect(loadPersistedLkgSlot(f.db, sessionId)?.jsonPrefix).toBe(before);
});
