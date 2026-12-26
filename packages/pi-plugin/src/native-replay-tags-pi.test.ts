import { expect, test } from "bun:test";
import { join } from "node:path";
import {
	copySessionStateForClone,
	getOrCreateSessionMeta,
} from "@magic-context/core/features/magic-context/storage";
import {
	readReplayEnvelope,
	updateReplayDocument,
} from "@magic-context/core/features/magic-context/storage-replay-document";
import {
	lkgContentDigestFromFields,
	lkgContentFields,
} from "@magic-context/core/hooks/magic-context/lkg-slot";
import { createTestTempDir } from "@magic-context/core/shared/test-temp-dir";
import {
	responsesModel,
	seedLegacyResponsesTagStrip,
	signedHistory,
} from "./__tests__/responses-signed-history";
import {
	newPiNativeLabelEntry,
	preparePiNativeResponseTags,
	publishPiNativeResponseTags,
} from "./native-replay-tags-pi";
import {
	piPreparedStructure,
	piPreparedStructureMismatch,
} from "./pi-dispatch-structure";
import type { PiLkgPassSnapshot } from "./pi-lkg";
import { createTestDb } from "./test-utils.test";

const cutoff = "piResponsesUnlabelledThroughTag";

function reply(label: number, stored: string, text = "Hello", id = "msg_old") {
	const message = signedHistory(stored, id);
	message.content[0].text = `§${label}§ ${text}`;
	return message;
}

type Reply = ReturnType<typeof reply>;
function prepare(
	db: ReturnType<typeof createTestDb>,
	sessionId: string,
	messages: Reply[],
	options: Partial<Parameters<typeof preparePiNativeResponseTags>[0]> = {},
) {
	const plan = preparePiNativeResponseTags({
		db,
		sessionId,
		messages,
		mayRebuild: false,
		tagging: true,
		entryId: (message) => (message as Reply).providerPayload.items[0].id,
		...options,
	});
	return {
		...plan,
		messages: messages.map(
			(message, index) => (plan.replacements.get(index) ?? message) as Reply,
		),
	};
}

const wire = (messages: Reply[]) =>
	messages.flatMap(({ providerPayload }) => providerPayload.items);

test("startup evidence is branch-bound and preserves the last saved label policy", () => {
	const db = createTestDb();
	const raw = reply(2, "Hello");
	const oldField = lkgContentFields(raw)!;
	const input: PiLkgPassSnapshot = {
		sessionId: "resumed",
		modelKey: "openai/gpt-5",
		providerKey: "openai",
		inputs: [
			{ id: "msg_old", fields: oldField, messageIndex: 0 },
			{ id: "fresh", fields: [], messageIndex: 1 },
		],
		preparationFailure: null,
		replayFailure: null,
		replayAnchorInputIndex: 0,
		pristineTail: [],
	};
	const saved = {
		jsonPrefix: JSON.stringify([raw]),
		piOutputEntryIds: ["msg_old"],
		inputIdSeq: ["msg_old"],
		inputContentDigests: [lkgContentDigestFromFields(oldField)],
		lastInputMessageId: "msg_old",
		capturedAt: 1,
		modelKey: input.modelKey,
		providerKey: input.providerKey,
	};
	try {
		expect(newPiNativeLabelEntry(saved, input, "fresh")).toBe("fresh");
		const wrongBranch = {
			...input,
			inputs: [{ ...input.inputs[0], id: "other" }, input.inputs[1]],
		};
		expect(newPiNativeLabelEntry(saved, wrongBranch, "fresh")).toBeUndefined();
		publishPiNativeResponseTags(db, "resumed", {
			observed: undefined,
			next: 0,
		});
		const fresh = reply(4, "New", "New", "fresh");
		const resumed = prepare(db, "resumed", [raw, fresh], {
			opening: true,
			input,
			saved,
		});
		expect(wire(resumed.messages).map((item) => item.content[0].text)).toEqual([
			"Hello",
			"§4§ New",
		]);
		expect(resumed.publication?.next).toBe(2);
		publishPiNativeResponseTags(db, "resumed", resumed.publication!);
		const sentLabel = structuredClone(raw);
		wire([sentLabel])[0].content[0].text = "§2§ Hello";
		const savedWithLabel = {
			...saved,
			jsonPrefix: JSON.stringify([sentLabel]),
		};
		expect(
			wire(
				prepare(db, "resumed", [raw], { input, saved: savedWithLabel })
					.messages,
			)[0].content[0].text,
		).toBe("§2§ Hello");
	} finally {
		db.close();
	}
});

test("an upgraded session replays its old bytes, numbers the new reply, then releases the old prefix only on an admitted rebuild", () => {
	const { dir, cleanup } = createTestTempDir("mc-pi-test-", "native-labels");
	const path = join(dir, "context.db");
	let db = createTestDb(path);
	const session = "upgrade";
	try {
		const old = reply(2, "§42§ Hello");
		const fresh = reply(4, "New reply", "New reply", "msg_new");
		seedLegacyResponsesTagStrip(db, session, old.providerPayload.items[0]);
		updateReplayDocument(db, session, (doc) => {
			doc.piNative = { toolInputs: {}, reasoningIds: ["old"] };
			return true;
		});
		const raw = [old, fresh];
		const pass = prepare(db, session, raw, { clearlyNew: () => "msg_new" });
		expect(wire(pass.messages).map((item) => item.content[0].text)).toEqual([
			"Hello",
			"§4§ New reply",
		]);
		expect(readReplayEnvelope(db, session)[cutoff]).toBeUndefined();
		expect(publishPiNativeResponseTags(db, session, pass.publication!)).toBe(
			true,
		);
		db.close();
		db = createTestDb(path);
		const held = prepare(db, session, raw);
		expect(JSON.stringify(wire(held.messages))).toBe(
			JSON.stringify(wire(pass.messages)),
		);
		const refused = prepare(db, session, raw, { mayRebuild: true });
		expect(refused.rebuilt).toBe(true);
		expect(wire(refused.messages).map((item) => item.content[0].text)).toEqual([
			"§2§ Hello",
			"§4§ New reply",
		]);
		// A refused pass never calls publish. Close and reopen before retrying.
		db.close();
		db = createTestDb(path);
		expect(readReplayEnvelope(db, session)[cutoff]).toBe(2);
		expect(JSON.stringify(wire(prepare(db, session, raw).messages))).toBe(
			JSON.stringify(wire(held.messages)),
		);
		const admitted = prepare(db, session, raw, { mayRebuild: true });
		expect(
			publishPiNativeResponseTags(db, session, admitted.publication!),
		).toBe(true);
		expect(readReplayEnvelope(db, session)).toMatchObject({
			[cutoff]: 0,
			piNative: { toolInputs: {}, reasoningIds: ["old"] },
		});
		expect(readReplayEnvelope(db, session)).not.toHaveProperty(
			"piResponsesTagStrips",
		);
		expect(JSON.stringify(wire(prepare(db, session, raw).messages))).toBe(
			JSON.stringify(wire(admitted.messages)),
		);
		expect(wire(raw).map((item) => item.content[0].text)).toEqual([
			"§42§ Hello",
			"New reply",
		]);
	} finally {
		db.close();
		cleanup();
	}
});

test("a new session labels its first replay; a fork retains its inherited cutoff", () => {
	const db = createTestDb();
	try {
		const first = prepare(db, "new", []);
		expect(publishPiNativeResponseTags(db, "new", first.publication!)).toBe(
			true,
		);
		const raw = [reply(2, "Hello")];
		const labelled = prepare(db, "new", raw);
		expect(wire(labelled.messages)[0].content[0].text).toBe("§2§ Hello");
		expect(labelled.rebuilt).toBe(false);
		expect(JSON.stringify(wire(prepare(db, "new", raw).messages))).toBe(
			JSON.stringify(wire(labelled.messages)),
		);
		const source = prepare(db, "source", raw);
		expect(
			publishPiNativeResponseTags(db, "source", {
				...source.publication!,
				next: 4,
			}),
		).toBe(true);
		db.prepare(
			"INSERT INTO tags (session_id, message_id, type, status, byte_size, tag_number) VALUES ('source', 'msg_old:p0', 'message', 'active', 1, 2)",
		).run();
		copySessionStateForClone(db, "source", "fork", {
			resolveBoundaryOrdinal: () => undefined,
			includeTag: () => true,
			includeMessageId: () => true,
			selectPendingPiMarker: () => null,
		});
		expect(readReplayEnvelope(db, "fork")[cutoff]).toBe(2);
		expect(
			wire(
				prepare(db, "fork", [...raw, reply(3, "New", "New", "fork_reply")])
					.messages,
			).map((item) => item.content[0].text),
		).toEqual(["Hello", "§3§ New"]);
	} finally {
		db.close();
	}
});

test("an admitted publication cannot overwrite a cutoff changed by another writer", () => {
	const db = createTestDb();
	try {
		const session = "cutoff-race";
		expect(
			publishPiNativeResponseTags(db, session, {
				observed: undefined,
				next: 2,
			}),
		).toBe(true);
		expect(
			publishPiNativeResponseTags(db, session, { observed: 2, next: 0 }),
		).toBe(true);
		expect(
			publishPiNativeResponseTags(db, session, {
				observed: undefined,
				next: 2,
			}),
		).toBe(false);
		expect(readReplayEnvelope(db, session)[cutoff]).toBe(0);
	} finally {
		db.close();
	}
});

test("native label editing keeps multipart metadata, reasoning and calls, and compares the selected bytes exactly", () => {
	const db = createTestDb();
	try {
		const raw = reply(2, "§42§ Hel", "Hello");
		const item = wire([raw])[0];
		item.content[0].annotations.push({ type: "url_citation" } as never);
		item.content.push({ type: "output_text", text: "lo", annotations: [] });
		const reasoning = {
			type: "reasoning",
			id: "rs_old",
			encrypted_content: "opaque",
			summary: [],
		};
		const call = {
			type: "function_call",
			id: "fc_old",
			call_id: "call_old",
			name: "read",
			arguments: "{}",
		};
		raw.providerPayload.items = [reasoning as never, item, call as never];
		const before = structuredClone(raw);
		const edited = prepare(db, "metadata", [raw], { mayRebuild: true });
		const expected = structuredClone(before);
		expected.providerPayload.items[1].content[0].text = "§2§ Hel";
		expect(edited.messages).toEqual([expected]);
		expect(raw).toEqual(before);
		expect(wire(edited.messages)[0]).toBe(reasoning);
		expect(wire(edited.messages)[2]).toBe(call);
		const cleaned = structuredClone(edited.messages);
		cleaned[0].providerPayload.items = [wire(cleaned)[1]];
		const plan = piPreparedStructure(cleaned, responsesModel, "omp");
		for (const text of ["§2§ Hel", "Hel", "§42§ Hel", "§2§ HeX"]) {
			const input = structuredClone(wire(cleaned));
			input[0].content[0].text = text;
			if (text === "§2§ Hel")
				expect(piPreparedStructureMismatch({ input }, plan)).toBeUndefined();
			else
				expect(piPreparedStructureMismatch({ input }, plan)).toContain(
					"comparison=assistant text",
				);
		}
	} finally {
		db.close();
	}
});

test.each([
	"body",
	"id",
	"phase",
	"ambiguous",
	"bad signature",
])("label preparation does not bind %s mismatches", (kind) => {
	const db = createTestDb();
	try {
		const message = reply(2, "§42§ Hello");
		if (kind === "body") message.content[0].text += " changed";
		if (kind === "id") wire([message])[0].id = "wrong";
		if (kind === "phase") wire([message])[0].phase = "commentary";
		if (kind === "ambiguous") message.content.push({ ...message.content[0] });
		if (kind === "bad signature") message.content[0].textSignature = "";
		const plan = prepare(db, kind, [message], { mayRebuild: true });
		expect(plan.messages[0]).toBe(message);
	} finally {
		db.close();
	}
});

test.each([
	"id",
	"phase",
	"native body",
	"duplicate native item",
	"null phase",
])("legacy replay never strips a changed %s", (kind) => {
	const db = createTestDb();
	try {
		const original = signedHistory();
		const native = wire([original])[0];
		if (kind === "null phase") Reflect.deleteProperty(native, "phase");
		seedLegacyResponsesTagStrip(db, kind, native);
		if (kind === "id") native.id = "msg_other";
		if (kind === "phase") native.phase = "commentary";
		if (kind === "native body") native.content[0].text += " changed";
		if (kind === "duplicate native item")
			original.providerPayload.items.push(structuredClone(native));
		if (kind === "null phase") Reflect.set(native, "phase", null);
		const existing = readReplayEnvelope(db, kind);
		expect(prepare(db, kind, [original]).messages[0]).toBe(original);
		expect(readReplayEnvelope(db, kind)).toEqual(existing);
	} finally {
		db.close();
	}
});

test("no native label is added when tagging is unavailable or replay state is unreadable", () => {
	const db = createTestDb();
	try {
		const message = reply(2, "Hello");
		const off = prepare(db, "off", [message], {
			tagging: false,
			mayRebuild: true,
		});
		expect(off.publication).toBeUndefined();
		expect(off.messages[0]).toBe(message);
		for (const raw of [
			"{",
			'{"version":3,"trailingBlank":{},"future":"preserve"}',
		]) {
			getOrCreateSessionMeta(db, "corrupt");
			db.prepare(
				"UPDATE session_meta SET trailing_blank_decisions = ? WHERE session_id = ?",
			).run(raw, "corrupt");
			const bad = prepare(db, "corrupt", [message], { mayRebuild: true });
			expect(bad.publication).toBeUndefined();
			expect(bad.messages[0]).toBe(message);
			expect(
				db
					.prepare(
						"SELECT trailing_blank_decisions AS raw FROM session_meta WHERE session_id = ?",
					)
					.get("corrupt"),
			).toEqual({ raw });
		}
	} finally {
		db.close();
	}
});
