import { expect, test } from "bun:test";
import {
	readReplayEnvelope,
	updateReplayDocument,
} from "@magic-context/core/features/magic-context/storage-replay-document";
import {
	responsesModel,
	seedLegacyResponsesTagStrip,
	signedHistory,
} from "./__tests__/responses-signed-history";
import { preparePiNativeResponseTags } from "./native-replay-tags-pi";
import {
	piPreparedStructure,
	piPreparedStructureMismatch,
} from "./pi-dispatch-structure";
import { createTestDb } from "./test-utils.test";

test("defer replay retains frozen native bytes after an allowed unsigned text rewrite", () => {
	const db = createTestDb();
	const sessionId = "signed-to-unsigned-replay";
	const prepared = () => {
		const message = signedHistory();
		message.content[0].text = "§2§ Hello";
		return [message];
	};
	try {
		seedLegacyResponsesTagStrip(
			db,
			sessionId,
			signedHistory().providerPayload.items[0],
		);
		updateReplayDocument(db, sessionId, (doc) => {
			doc.piResponsesUnlabelledThroughTag = 2;
			return true;
		});
		const hold = (messages: ReturnType<typeof prepared>) => {
			const plan = preparePiNativeResponseTags({
				db,
				sessionId,
				messages,
				mayRebuild: false,
				tagging: true,
			});
			return [
				(plan.replacements.get(0) ?? messages[0]) as ReturnType<
					typeof signedHistory
				>,
			];
		};
		const rebuilding = hold(prepared());
		const served = rebuilding[0].providerPayload.items;
		expect(served[0].content[0].text).toBe("Hello");
		expect(
			piPreparedStructureMismatch(
				{ input: served },
				piPreparedStructure(rebuilding, responsesModel, "omp"),
			),
		).toBeUndefined();
		const ledger = readReplayEnvelope(db, sessionId);

		const deferred = prepared();
		// Oh My Pi removes text signatures when its assistant-message hook rewrites
		// text. The request comparison below accepts the resulting unsigned form.
		deferred[0].content[0].text = "Hello";
		Reflect.deleteProperty(deferred[0].content[0], "textSignature");
		const replay = hold(deferred);
		expect(readReplayEnvelope(db, sessionId)).toEqual(ledger);
		const replayed = replay[0].providerPayload.items;
		expect(
			piPreparedStructureMismatch(
				{ input: replayed },
				piPreparedStructure(replay, responsesModel, "omp"),
			),
		).toBeUndefined();
		// Replay the previously served result after its text signature is removed;
		// this pass must not discover or apply a new strip.
		expect(replayed).toEqual(served);
	} finally {
		db.close();
	}
});
