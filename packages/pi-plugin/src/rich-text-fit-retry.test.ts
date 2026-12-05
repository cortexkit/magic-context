import { afterEach, expect, test } from "bun:test";
import { freezePiContentDecision } from "@magic-context/core/features/magic-context/pi-content-decisions";
import { getTagsBySession } from "@magic-context/core/features/magic-context/storage";
import {
	fixture,
	type Message,
	type Model,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import {
	assistantMessage,
	heavyReasoningUsage,
	toolResultMessage,
} from "./test-utils.test";

afterEach(runCleanups);

// The handler's real signed-thinking fit retry runs the pipeline again on a
// deep copy of the messages. A rich row whose list is kept (here its plain
// copy differs from the list by a leading space) must stay kept on that copy:
// the old reminder inside it stays in the host's body and the tag goes in
// front of the list. The answer is read from the pass's starting snapshot,
// which a deep copy cannot lose.
for (const form of ["bare string", "list"] as const)
	test(`a served fit retry keeps a mismatched ${form} rich row kept: the reminder stays and the tag goes in front`, async () => {
		const future = Date.now() + 3_600_000;
		const model: Model = {
			id: "claude-opus-5-5",
			provider: "anthropic",
			api: "anthropic-messages",
			contextWindow: 100_000,
			maxTokens: 4096,
		};
		const reminder = "\n<system-reminder>OLD_FIT_REMINDER</system-reminder>";
		const hostText = `FIT REQUEST${reminder}`;
		const target: Message = {
			role: "user",
			content: [{ type: "text", text: ` ${hostText}` }],
			richText: form === "bare string" ? hostText : [hostText],
			timestamp: future,
		};
		const session = `rich-fit-retry-${form.replace(" ", "-")}`;
		const historyTail: Message[] = [
			assistantMessage("first done", future + 10, {
				provider: model.provider,
				model: model.id,
				api: model.api,
			}),
			{
				role: "user",
				content: [{ type: "text", text: "SECOND" }],
				timestamp: future + 20,
			},
			assistantMessage("second done", future + 30, {
				provider: model.provider,
				model: model.id,
				api: model.api,
			}),
			{
				role: "user",
				content: [{ type: "text", text: "ANCHOR" }],
				richText: ["ANCHOR"],
				timestamp: future + 40,
			},
		];
		const { richText: _richText, ...withoutRich } = target;
		const initial = [withoutRich as Message, ...historyTail];
		const f = fixture(
			session,
			initial,
			model,
			{ scheduler: { executeThresholdPercentage: 65 } },
			true,
		);
		await f.pass(0, initial);
		// A reminder strip decided on an earlier pass: its replay is an edit
		// inside the row's text.
		const targetTag = getTagsBySession(f.db, session).find((tag) =>
			tag.messageId.startsWith(`entry-${future}`),
		);
		expect(targetTag).toBeDefined();
		expect(
			freezePiContentDecision(
				f.db,
				session,
				"reminder-strip",
				targetTag?.messageId as string,
			),
		).toBe(true);
		const call = assistantMessage("", future + 100, {
			provider: model.provider,
			model: model.id,
			api: model.api,
			stopReason: "toolUse",
			usage: heavyReasoningUsage(),
			content: [
				{
					type: "thinking",
					thinking: "heavy thought ".repeat(20_000),
					thinkingSignature: "fit-sig",
				},
				{
					type: "toolCall",
					id: "fit-call",
					name: "read",
					arguments: { path: "a.ts" },
				},
			],
		}) as Message;
		// The result size that makes the pass take the retry and fit after it.
		for (const repeat of [10_000, 12_000, 14_000, 16_000, 18_000]) {
			const source = [
				target,
				...historyTail,
				call,
				toolResultMessage(
					"fit-call",
					"LARGE FIT RESULT ".repeat(repeat),
					future + 102,
				) as Message,
			];
			const before = f.results.length;
			const out = await f.pass(66, source).catch(() => undefined);
			if (f.results.length - before < 2) continue;
			expect(out).toBeDefined();
			const row = out?.find((m) => m.timestamp === future) as Message;
			expect(row.richText).toEqual([
				expect.stringMatching(/^§\d+§ $/),
				hostText,
			]);
			return;
		}
		throw new Error("no pass took the fit retry");
	}, 120_000);
