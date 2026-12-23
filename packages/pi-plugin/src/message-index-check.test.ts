import { afterEach, beforeEach, expect, it, jest } from "bun:test";
import {
	__resetMessageIndexAsyncForTests,
	isSessionReconciled,
} from "@magic-context/core/features/magic-context/message-index-async";
import { searchMessageHistory } from "@magic-context/core/features/magic-context/search";
import {
	BOOT_QUIET_MS,
	setBootQuietPeriodForTests,
} from "@magic-context/core/plugin/boot-quiet";
import {
	clearContextHandlerSession,
	registerPiContextHandler,
} from "./context-handler";
import { schedulePiAssistantIndexOnMessageEnd } from "./message-end-index-pi";
import {
	assistantMessage,
	createFakePi,
	createTestDb,
	fakeContext,
	userMessage,
} from "./test-utils.test";

const sessionId = "ses-pi-index-check";

beforeEach(() => {
	jest.useFakeTimers({ doNotFake: ["setImmediate", "performance"] });
});
afterEach(() => {
	jest.useRealTimers();
	setBootQuietPeriodForTests(null);
	clearContextHandlerSession(sessionId);
	__resetMessageIndexAsyncForTests();
});

async function advance(ms: number): Promise<void> {
	jest.advanceTimersByTime(ms);
	for (let turn = 0; turn < 20; turn++)
		await new Promise<void>((resolve) => setImmediate(resolve));
}

it("keeps the last answer when the first index run comes after the turn", async () => {
	const db = createTestDb();
	try {
		// Pi has just started, so background index runs wait for two minutes.
		setBootQuietPeriodForTests(Date.now());
		const fake = createFakePi();
		registerPiContextHandler(fake.pi as never, { db });
		const ids = ["question"];
		const messages = [userMessage("what is the plan", 1)];
		const ctx = fakeContext(sessionId, process.cwd(), ids, messages);
		await fake.handlers.get("context")?.(
			{ type: "context", messages: [...messages] } as never,
			ctx as never,
		);
		await advance(100);

		// The model answers, and the turn is over: no further context pass runs.
		const answer = assistantMessage("quartzanswer is the plan", 2);
		schedulePiAssistantIndexOnMessageEnd(db, sessionId, answer, {
			readBranch: () => ctx.sessionManager.getBranch(),
		});
		ids.push("answer");
		messages.push(answer);
		await advance(100);
		const found = () =>
			searchMessageHistory(db, {
				sessionId,
				query: "quartzanswer",
				probes: [],
				limit: 10,
				collectDiagnostics: false,
				dateRange: null,
			}).results.map((hit) => hit.messageId);
		expect(found()).toEqual(["answer"]);

		// The waiting run reads the branch as the last context pass saw it.
		await advance(BOOT_QUIET_MS);
		expect(isSessionReconciled(sessionId)).toBe(true);
		expect(found()).toEqual(["answer"]);
	} finally {
		db.close();
	}
});
