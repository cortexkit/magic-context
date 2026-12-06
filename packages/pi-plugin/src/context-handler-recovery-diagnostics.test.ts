import { expect, spyOn, test } from "bun:test";
import { updateSessionMeta } from "@magic-context/core/features/magic-context/storage";
import * as sqlite from "@magic-context/core/shared/sqlite";
import { assertPiRefusedDispatch } from "./__tests__/dispatch-probe";
import {
	__test,
	clearContextHandlerSession,
	registerPiContextHandler,
} from "./context-handler";
import { __setPiHarnessKindForTesting } from "./pi-harness-kind";
import * as fitEnvelope from "./pi-lkg-fit-envelope";
import * as tagSnapshot from "./tag-snapshot-pi";
import {
	createFakePi,
	createTestDb,
	fakeContext,
	userMessage,
} from "./test-utils.test";

const cases = [
	{
		name: "missing envelope at 29.67 s refuses and reports the fit refusal",
		elapsed: 29666,
		envelope: "",
		recovery:
			"saved request did not pass the fit check: request sizes are incomplete",
		fitLog: "raw_fallback_refused completeness=partial",
	},
	{
		name: "complete envelope at 29.67 s refuses and reports the rebuilt request",
		elapsed: 29666,
		envelope: "System prompt.",
		recovery: "saved request rebuilt; not sent",
		fitLog: "lkg_fit_basis=host_metadata",
	},
	{
		name: "complete envelope at 24 s serves the fitting saved request",
		elapsed: 24000,
		envelope: "System prompt.",
		served: true,
		recovery: "fitting LKG replay",
		fitLog: "lkg_fit_basis=host_metadata",
	},
	{
		name: "over-window replay refuses and names the context window",
		elapsed: 24000,
		envelope: "System prompt.",
		tail: "x".repeat(500_000),
		recovery:
			"saved request did not pass the fit check: request exceeds the context window",
		fitLog: "raw_fallback_over_context_limit",
	},
	{
		name: "a missing saved request reports that recovery started",
		elapsed: 20999,
		noSavedRequest: true,
		recovery: "started; saved request not rebuilt",
		fitLog: "LKG unavailable (lkg_miss)",
	},
	{
		name: "expiry before replay keeps the no-managed-result notice",
		elapsed: 25000,
		noSavedRequest: true,
		recovery: "no managed result; refused",
	},
	{
		name: "a failed writer probe does not colour a later unrelated refusal",
		elapsed: 25000,
		earlyProbe: true,
		envelope: "",
		recovery: "no managed result; refused",
		fitLog: "raw_fallback_refused completeness=partial",
	},
];

for (const [index, fixture] of cases.entries()) {
	test(fixture.name, async () => {
		const db = createTestDb();
		const sessionId = `recovery-diagnostics-${index}`;
		const fake = createFakePi();
		const notices: string[] = [];
		const logs: string[] = [];
		let now = 0;
		let aborts = 0;
		let failPipeline = false;
		let advanceOnEnvelope = false;
		let simulateBusy = false;
		const clock = spyOn(performance, "now").mockImplementation(() => now);
		const readEnvelope = fitEnvelope.readPiLkgFitEnvelope;
		const envelope = spyOn(
			fitEnvelope,
			"readPiLkgFitEnvelope",
		).mockImplementation((...args) => {
			if (advanceOnEnvelope) now = fixture.elapsed;
			return readEnvelope(...args);
		});
		const readFallbackRows = tagSnapshot.readPiFallbackTagRows;
		const snapshot = spyOn(
			tagSnapshot,
			"readPiFallbackTagRows",
		).mockImplementation((...args) => {
			if (failPipeline) {
				failPipeline = false;
				now = fixture.envelope === undefined ? fixture.elapsed : 20999;
				advanceOnEnvelope = fixture.envelope !== undefined;
				throw new Error(
					"fixture: interrupted pipeline after HARD fold decision",
				);
			}
			return readFallbackRows(...args);
		});
		const acquireWriter = sqlite.withAsyncPrivilegedWriter;
		const writer = spyOn(
			sqlite,
			"withAsyncPrivilegedWriter",
		).mockImplementation(async (store, run, options) => {
			if (simulateBusy && options?.beforeRetry) {
				simulateBusy = false;
				await options.beforeRetry(
					new sqlite.SqliteAcquisitionBusyError(undefined),
				);
			}
			return acquireWriter(store, run, options);
		});
		const restoreLog = __test.setLkgRecoveryLogObserverForTests((line) =>
			logs.push(line),
		);
		const restorePipeline = __test.setBeforePipelineForTests(async () => {
			if (
				fixture.earlyProbe &&
				logs.some((line) => line.includes("completeness=partial"))
			)
				now = fixture.elapsed;
		});
		__setPiHarnessKindForTesting("omp");
		try {
			updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });
			registerPiContextHandler(
				{
					...fake.pi,
					appendEntry: (_name: string, data: { message: string }) =>
						notices.push(data.message),
					getAllTools: () => [],
				} as never,
				{ db, injection: { injectionBudgetTokens: 10_000 } },
			);
			const head = userMessage("original prompt", 1);
			const headIds = ["head"];
			const raw = [
				structuredClone(head),
				userMessage(fixture.tail ?? "new tail", 2),
			];
			const makeContext = (
				messages: typeof raw,
				ids: string[],
				prompt: string,
			) => ({
				...fakeContext(sessionId, process.cwd(), ids, messages),
				model: {
					provider: "openai-codex",
					id: "gpt-5.6-sol",
					contextWindow: 100_000,
					maxTokens: 10_000,
				},
				getSystemPrompt: () => prompt,
				abort: () => aborts++,
			});
			const ctx = makeContext(
				raw,
				[...headIds, "tail"],
				fixture.envelope ?? "System prompt.",
			);
			const emit = (name: string, event: unknown = {}, context = ctx) => {
				const handler = fake.handlers.get(name);
				if (!handler) throw new Error(`Missing ${name} handler`);
				return handler(event as never, context as never);
			};
			let captured: unknown[] | undefined;
			if (!fixture.noSavedRequest) {
				const first = (await emit(
					"context",
					{ messages: [head] },
					makeContext([head], headIds, "System prompt."),
				)) as { messages: unknown[] };
				captured = structuredClone(first.messages);
				expect(captured).not.toEqual([head]);
				await new Promise<void>((resolve) => setImmediate(resolve));
			}
			emit("agent_start");
			const pristine = structuredClone(raw);
			failPipeline = !fixture.earlyProbe;
			simulateBusy = fixture.earlyProbe === true;
			const returned = (await emit("context", { messages: raw })) as {
				messages: unknown[];
			};
			const summaries = logs.filter((line) =>
				line.startsWith("recovery stages:"),
			);
			if (fixture.earlyProbe) {
				expect(logs).toContain(
					"recovery entered: attempt=writer_retry failure=storage_busy site=BEGIN IMMEDIATE",
				);
				// The writer-retry replay brings the saved request up to the store's
				// drops before its fit check, so it reports those stages too.
				expect(summaries).toEqual([
					"recovery stages: attempt=writer_retry savedRequestLoad=0.0ms identityCheck=0.0ms replayRebuild=0.0ms reasoningPrefixCheck=0.0ms transcriptBuild=0.0ms tagSnapshotCheck=0.0ms tagSnapshotSync=0.0ms storedDropApplication=0.0ms envelopeRead=0.0ms fitCheck=0.0ms slow>=100ms=[]",
				]);
			} else if (fixture.envelope !== undefined) {
				expect(logs[0]).toBe(
					"recovery entered: attempt=failed_pass failure=degraded_pass",
				);
				expect(summaries).toHaveLength(1);
				for (const stage of [
					"savedRequestLoad",
					"identityCheck",
					"replayRebuild",
					"transcriptBuild",
					"tagSnapshotCheck",
					"tagSnapshotSync",
					"storedDropApplication",
					"reasoningPrefixCheck",
					"fitCheck",
				])
					expect(summaries[0]).toContain(`${stage}=0.0ms`);
				expect(summaries[0]).toContain(
					`envelopeRead=${(fixture.elapsed - 20999).toFixed(1)}ms`,
				);
				expect(summaries[0]).toEndWith("slow>=100ms=[envelopeRead]");
			} else if (fixture.elapsed < 25000) {
				expect(summaries).toHaveLength(1);
				expect(summaries[0]).not.toContain("fitCheck=");
			} else {
				expect(summaries).toEqual([]);
			}
			if (fixture.fitLog) expect(logs.join("\n")).toContain(fixture.fitLog);
			if (fixture.served) {
				expect(aborts).toBe(0);
				expect(notices).toEqual([]);
				expect(returned.messages).toEqual([...(captured ?? []), pristine[1]]);
				// End the run so the later dispatch is refused and exposes its recovery diagnostic.
				emit("agent_end");
			} else {
				expect(aborts).toBe(1);
				expect(returned.messages).toEqual(pristine);
				expect(notices[0]).toContain(`elapsed=${fixture.elapsed}ms`);
			}
			const dispatch = emit("before_provider_request", {
				payload: { messages: returned.messages },
			});
			expect(notices).toHaveLength(1);
			assertPiRefusedDispatch(dispatch, notices[0]);
			expect(notices[0]).toContain(`recovery=${fixture.recovery}`);
		} finally {
			__setPiHarnessKindForTesting(undefined);
			restorePipeline();
			restoreLog();
			writer.mockRestore();
			snapshot.mockRestore();
			envelope.mockRestore();
			clock.mockRestore();
			clearContextHandlerSession(sessionId);
			db.close();
		}
	});
}
