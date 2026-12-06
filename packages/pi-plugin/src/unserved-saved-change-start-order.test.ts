/// <reference types="bun-types" />
// A session whose saved thinking removals predate the end-of-pass order (a
// binding-mismatch entry and no end-order marker) replays them only at pass
// start. Every removal a pass saves must still leave the request that pass
// returns. A signed tool step is served and held; memory changes (and the head
// is cleared, or soft-refreshed at 94%); the next pass meets a busy store at
// its first counter write, or none. The oracle: the served request must not
// carry the step's signed thinking behind bytes that differ from the request
// served before the thinking was produced. From an independent check.
import { expect, spyOn, test } from "bun:test";
import { insertMemory } from "@magic-context/core/features/magic-context/memory";
import { resolveProjectIdentity } from "@magic-context/core/features/magic-context/memory/project-identity";
import {
	addMergedReasoningStrippedIds,
	getMergedReasoningStrippedIds,
	THINKING_BINDING_STRIP_ORDER_END_MARKER,
	thinkingBindingRecoveryFrozenId,
} from "@magic-context/core/features/magic-context/storage-meta-persisted";
import { bumpProjectMemoryEpoch } from "@magic-context/core/features/magic-context/storage-project-state";
import * as savedChangeRecord from "@magic-context/core/features/magic-context/storage-unserved-rewrite";
import * as loggerModule from "@magic-context/core/shared/logger";
import {
	fixture,
	type Message,
	opus,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import {
	assistantMessage,
	heavyReasoningUsage,
	toolResultMessage,
	userMessage,
} from "./test-utils.test";

let stamp = 50_000;
const tick = () => ++stamp;
const THINK = ["thinking", "redactedThinking", "redacted_thinking"];
const projected = (m: Message) => {
	const c = m.content;
	const parts =
		typeof c === "string"
			? [{ type: "text", text: c }]
			: Array.isArray(c)
				? c
				: [];
	return JSON.stringify({
		role: m.role,
		toolCallId: m.toolCallId,
		parts: (parts as Message[]).filter((p) => !THINK.includes(String(p.type))),
	});
};
const sigsOf = (ms: Message[]) =>
	ms.flatMap((m) =>
		m.role === "assistant" && Array.isArray(m.content)
			? (m.content as Message[])
					.filter((p) => typeof p.thinkingSignature === "string")
					.map((p) => String(p.thinkingSignature))
			: [],
	);
const startOrderOf = (ledger: Set<string>) =>
	!ledger.has(THINKING_BINDING_STRIP_ORDER_END_MARKER) &&
	[...ledger].some((x) => x.startsWith("binding_mismatch:"));

for (const START of [true, false])
	for (const BUSY of [true, false])
		for (const host of ["pi", "omp"] as const)
			for (const headEvent of ["clear+memory", "memory-soft"] as const)
				test(`${host} ${START ? "start" : "end"} order, ${headEvent}, ${BUSY ? "busy head pre-execution" : "no fault"} under a hold`, async () => {
					const session = `so-${host}-${headEvent}-${START}-${BUSY}`;
					const project = resolveProjectIdentity(process.cwd());
					const history: Message[] = [
						userMessage(
							"start-order question: please look at the repository and report",
							tick(),
						) as Message,
					];
					const f = fixture(
						session,
						history,
						opus,
						{
							protectedTags: 0,
							heuristics: {},
							injection: { injectionBudgetTokens: 10_000, memoryEnabled: true },
						},
						host === "omp",
					);
					const logs: string[] = [];
					const logSpy = spyOn(loggerModule, "sessionLog").mockImplementation(((
						...a: unknown[]
					) => {
						logs.push(a.slice(1).map(String).join(" "));
					}) as never);
					try {
						await f.pass(0, history);
						await f.pass(0, history);
						if (START)
							addMergedReasoningStrippedIds(f.db, session, [
								thinkingBindingRecoveryFrozenId("entry-legacy-gone"),
							]);
						const birth = await f.pass(0, history);
						const sig = `so-sig-${host}`;
						history.push(
							assistantMessage("", tick(), {
								api: opus.api,
								provider: opus.provider,
								model: opus.id,
								stopReason: "toolUse",
								usage: heavyReasoningUsage(20000),
								content: [
									{
										type: "thinking",
										thinking: "step 1",
										thinkingSignature: sig,
									},
									{
										type: "toolCall",
										id: "so-call-1",
										name: "bash",
										arguments: { command: "seq 1" },
									},
								],
							}) as Message,
						);
						history.push({
							...(toolResultMessage(
								"so-call-1",
								`1\n${"output line\n".repeat(30)}`,
								tick(),
							) as Message),
							toolName: "bash",
						} as Message);
						const p1 = await f.pass(0, history);
						insertMemory(f.db, {
							projectPath: project,
							category: "USER_DIRECTIVES",
							content: `start-order directive ${host}`,
						} as never);
						bumpProjectMemoryEpoch(f.db, project);
						if (headEvent === "clear+memory") f.forceFold();
						const ledgerBefore = getMergedReasoningStrippedIds(f.db, session);
						const busy = !BUSY
							? { mockRestore() {} }
							: spyOn(
									savedChangeRecord,
									"raiseRewriteEpoch",
								).mockImplementationOnce(() => {
									throw new Error("SQLITE_BUSY: probe");
								});
						logs.length = 0;
						let p2: Message[] | null = null;
						let refused = "";
						try {
							p2 = await f.pass(headEvent === "memory-soft" ? 94 : 0, history);
						} catch (e) {
							refused = String((e as Error).message).slice(0, 120);
						}
						busy.mockRestore();
						const bust2 = (
							f.results.at(-1) as { bustedThisPass?: boolean } | undefined
						)?.bustedThisPass;
						const p2Logs = logs
							.filter((l) =>
								/pre-execution|history head sent|strip|first.render|materializ|served check|permission/i.test(
									l,
								),
							)
							.map((l) => l.slice(0, 200));
						const ledgerAfter = getMergedReasoningStrippedIds(f.db, session);
						const at = p2 ? p2.findIndex((m) => sigsOf([m]).includes(sig)) : -1;
						const changedAt =
							p2 && at >= 0
								? p2
										.slice(0, at)
										.map(projected)
										.findIndex((x, i) => x !== projected(birth[i] as Message))
								: -1;
						const lengthChanged = p2 && at >= 0 ? at !== birth.length : false;
						const violation =
							p2 && at >= 0 && (changedAt >= 0 || lengthChanged)
								? `sig kept at ${at}, first changed message ${changedAt} (birth length ${birth.length})`
								: null;
						const p3 = await f.pass(0, history);
						const p3At = p3.findIndex((m) => sigsOf([m]).includes(sig));
						const p3Changed =
							p3At >= 0
								? p3
										.slice(0, p3At)
										.map(projected)
										.findIndex((x, i) => x !== projected(birth[i] as Message))
								: -1;
						const record = JSON.stringify({
							startOrderBefore: startOrderOf(ledgerBefore),
							startOrderAfter: startOrderOf(ledgerAfter),
							p1Sig: sigsOf(p1).includes(sig),
							p2: p2 ? { sigs: sigsOf(p2), bust: bust2 } : { refused },
							p3: { sigs: sigsOf(p3), changedBeforeSig: p3Changed },
							logs: p2Logs,
						});
						expect(startOrderOf(ledgerBefore), record).toBe(START);
						expect(violation, record).toBeNull();
						expect(p3At < 0 || p3Changed < 0, record).toBe(true);
					} finally {
						logSpy.mockRestore();
						runCleanups();
					}
				}, 60_000);
