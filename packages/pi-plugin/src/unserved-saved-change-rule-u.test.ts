/// <reference types="bun-types" />
// The saved-change record on Pi and Oh My Pi, under store faults and other
// writers: on a model that is not prefix-bound the record never ends or
// changes a request; a pass that saw another writer's raise never settles it;
// the final head check also covers a permitted pass whose head was not saved,
// and stays silent when it was.
import { expect, spyOn, test } from "bun:test";
import { withLostReplayCas } from "@magic-context/core/features/magic-context/__tests__/replay-cas-fault";
import { appendCompartments } from "@magic-context/core/features/magic-context/compartment-storage";
import { insertMemory } from "@magic-context/core/features/magic-context/memory";
import { resolveProjectIdentity } from "@magic-context/core/features/magic-context/memory/project-identity";
import {
	appendM0Mutation,
	getPendingOps,
	getTagsBySession,
	queuePendingOp,
} from "@magic-context/core/features/magic-context/storage";
import { bumpProjectMemoryEpoch } from "@magic-context/core/features/magic-context/storage-project-state";
import { updateReplayDocument } from "@magic-context/core/features/magic-context/storage-replay-document";
import { writeSessionRenderCache } from "@magic-context/core/features/magic-context/storage-session-cache";
import * as rec from "@magic-context/core/features/magic-context/storage-unserved-rewrite";
import { executeFlushCounted } from "@magic-context/core/hooks/magic-context/execute-flush";
import { dropSlot } from "@magic-context/core/hooks/magic-context/lkg-slot";
import * as loggerModule from "@magic-context/core/shared/logger";
import type { Database } from "@magic-context/core/shared/sqlite";
import {
	fixture,
	type Message,
	opus,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import { signalPiHistoryRefresh } from "./context-handler";
import {
	assistantMessage,
	heavyReasoningUsage,
	toolResultMessage,
	userMessage,
} from "./test-utils.test";

const sonnet = {
	...opus,
	id: "claude-sonnet-4-5",
	name: "claude-sonnet-4-5",
} as typeof opus;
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
const sigsOf = (ms: Message[] | null) =>
	(ms ?? []).flatMap((m) =>
		m.role === "assistant" && Array.isArray(m.content)
			? (m.content as Message[])
					.filter((p) => typeof p.thinkingSignature === "string")
					.map((p) => String(p.thinkingSignature))
			: [],
	);
/** First changed message in front of `sig`, against the request served before `sig` was produced. */
function gaProblem(
	birth: Message[],
	now: Message[] | null,
	sig: string,
): string | null {
	if (!now) return null;
	const at = now.findIndex((m) => sigsOf([m]).includes(sig));
	if (at < 0) return null;
	if (at !== birth.length)
		return `prefix ${at} messages, birth ${birth.length}`;
	const i = now
		.slice(0, at)
		.map(projected)
		.findIndex((x, k) => x !== projected(birth[k] as Message));
	return i >= 0 ? `message ${i} changed` : null;
}

let stamp = 70_000;
const norm = (v: unknown): unknown =>
	v instanceof Uint8Array ? Buffer.from(v).toString("utf8") : v;
function track(db: Database) {
	let active = false;
	let writes: string[] = [];
	const note = (sql: string, args: unknown[]) => {
		if (active && /^\s*(INSERT|UPDATE|DELETE|REPLACE)/i.test(sql))
			writes.push(
				JSON.stringify([sql.replace(/\s+/g, " ").trim(), args.map(norm)]),
			);
	};
	const exec = db.exec.bind(db);
	db.exec = ((sql: string) => {
		note(sql, []);
		return exec(sql);
	}) as never;
	const prepare = db.prepare.bind(db);
	db.prepare = ((sql: string) => {
		const statement = prepare(sql) as { run: (...a: unknown[]) => unknown };
		const run = statement.run.bind(statement);
		Object.defineProperty(statement, "run", {
			value: (...args: unknown[]) => {
				note(sql, args);
				return run(...args);
			},
		});
		return statement;
	}) as never;
	return {
		start() {
			writes = [];
			active = true;
		},
		stop() {
			active = false;
			return writes;
		},
		/** Applies a fault to the replay-document compare-and-swap while `run` runs. */
		withFault<R>(kind: "lost" | "busy", run: () => R): R {
			return withLostReplayCas(db, run, kind);
		},
	};
}

type Logs = { session: string[]; refused: string[] };
async function capturePass(
	f: ReturnType<typeof fixture>,
	percent: number,
	history: Message[],
	model: typeof opus,
) {
	const logs: Logs = { session: [], refused: [] };
	const s1 = spyOn(loggerModule, "sessionLog").mockImplementation(((
		...a: unknown[]
	) => {
		logs.session.push(a.slice(1).map(String).join(" ").slice(0, 240));
	}) as never);
	const s2 = spyOn(loggerModule, "log").mockImplementation(((
		...a: unknown[]
	) => {
		const line = a.map(String).join(" ");
		if (/CONTEXT REFUSED/.test(line)) logs.refused.push(line.slice(0, 400));
	}) as never);
	const before = f.results.length;
	let out: Message[] | null = null;
	let threw = "";
	try {
		out = await f.pass(percent, history, model);
	} catch (e) {
		threw = String((e as Error).message).slice(0, 200);
	}
	s1.mockRestore();
	s2.mockRestore();
	const completed = f.results.length > before;
	return {
		out,
		threw,
		completed,
		bust: completed
			? (f.results.at(-1) as { bustedThisPass?: boolean }).bustedThisPass
			: undefined,
		permitted: completed ? f.results.at(-1)?.prefixBustPermitted : undefined,
		logs,
	};
}

async function setup(
	host: "pi" | "omp",
	name: string,
	model: typeof opus,
	reasoning: number,
	completedTurn = false,
) {
	stamp = 70_000;
	const session = `c3-${name}-${host}`;
	const history: Message[] = [
		userMessage(
			"third check: please look at the repository and report the layout",
			++stamp,
		) as Message,
	];
	const f = fixture(
		session,
		history,
		model,
		{
			protectedTags: 0,
			heuristics: {},
			injection: { injectionBudgetTokens: 10_000, memoryEnabled: true },
		},
		host === "omp",
	);
	const w = track(f.db as never);
	await f.pass(0, history, model);
	const birth = await f.pass(0, history, model);
	const sig = `c3-sig-${name}`;
	if (completedTurn) {
		history.push(
			assistantMessage("answer one", ++stamp, {
				api: model.api,
				provider: model.provider,
				model: model.id,
				usage: heavyReasoningUsage(reasoning),
				content: [
					{ type: "thinking", thinking: "answer", thinkingSignature: sig },
					{ type: "text", text: "answer one" },
				],
			}) as Message,
		);
		history.push(
			userMessage("follow-up: continue with the next part", ++stamp) as Message,
		);
	} else {
		history.push(
			assistantMessage("", ++stamp, {
				api: model.api,
				provider: model.provider,
				model: model.id,
				stopReason: "toolUse",
				usage: heavyReasoningUsage(reasoning),
				content: [
					{ type: "thinking", thinking: "step 1", thinkingSignature: sig },
					{
						type: "toolCall",
						id: "c3-call-1",
						name: "bash",
						arguments: { command: "seq 1" },
					},
				],
			}) as Message,
		);
		history.push({
			...(toolResultMessage(
				"c3-call-1",
				`1\n${"output line for the probe\n".repeat(30)}`,
				++stamp,
			) as Message),
			toolName: "bash",
		} as Message);
	}
	const warm = await f.pass(0, history, model);
	return { f, w, session, history, birth, sig, warm };
}
const queueUserDrop = (f: ReturnType<typeof fixture>, session: string) => {
	const tag = getTagsBySession(f.db, session).find(
		(t) => t.type === "message" && t.status === "active",
	);
	if (!tag) throw new Error("no user tag");
	queuePendingOp(f.db, session, tag.tagNumber, "drop");
	return tag.tagNumber;
};
const state = (f: ReturnType<typeof fixture>, session: string) => ({
	queued: getPendingOps(f.db, session).length,
	dropped: getTagsBySession(f.db, session)
		.filter((t) => t.status === "dropped")
		.map((t) => t.tagNumber),
	counters: rec.readUnservedRewrite(f.db, session),
});
const HOSTS = ["pi", "omp"] as const;

const project = () => resolveProjectIdentity(process.cwd());
const changeMemory = (
	f: ReturnType<typeof fixture>,
	sessionId: string,
	text: string,
) => {
	insertMemory(f.db, {
		projectPath: project(),
		category: "USER_DIRECTIVES",
		content: text,
	} as never);
	bumpProjectMemoryEpoch(f.db, project());
	appendM0Mutation(f.db, {
		sessionId,
		mutationType: "recomp_boundary_change",
		targetId: null,
		queuedAt: Date.now(),
	});
};

// A busy store or a lost compare-and-swap at the permission raise, on a model
// that is not prefix-bound: the request is the one an unfaulted pass sends,
// with or without a last good request to fall back on.
for (const host of HOSTS)
	for (const fault of ["lost", "busy"] as const)
		for (const lkg of ["with-lkg", "no-lkg"] as const)
			test(`${host}: on a model that is not prefix-bound a ${fault} permission raise changes nothing (${lkg})`, async () => {
				const run = async (faulted: boolean) => {
					try {
						const s = await setup(host, `u2-perm-${lkg}`, sonnet, 20000);
						queueUserDrop(s.f, s.session);
						if (lkg === "no-lkg") dropSlot(s.session, "no last good request");
						let calls = 0;
						const original = rec.raiseRewriteEpoch;
						const spy = faulted
							? spyOn(rec, "raiseRewriteEpoch").mockImplementation(((
									...a: Parameters<typeof original>
								) => {
									calls++;
									return calls === 1
										? s.w.withFault(fault, () => original(...a))
										: original(...a);
								}) as never)
							: undefined;
						const p = await capturePass(s.f, 90, s.history, sonnet);
						spy?.mockRestore();
						return {
							calls,
							threw: p.threw,
							messages: JSON.stringify(p.out),
							dropped: state(s.f, s.session).dropped.length,
						};
					} finally {
						runCleanups();
					}
				};
				const plain = await run(false);
				const faulted = await run(true);
				expect(faulted.calls).toBeGreaterThan(0);
				expect(faulted.threw).toBe("");
				expect(faulted.messages).toBe(plain.messages);
				expect(faulted.dropped).toBe(plain.dropped);
			}, 60_000);

// Another process's /ctx-flush lands at a permitted pass's own raise, on a
// model that is not prefix-bound with thinking in the open turn: the pass is
// served as when the flush lands before it.
for (const host of HOSTS)
	for (const lkg of ["with-lkg", "no-lkg"] as const)
		test(`${host}: on a model that is not prefix-bound another writer's raise neither strips nor refuses (${lkg})`, async () => {
			const run = async (atRaise: boolean) => {
				try {
					const s = await setup(host, `u2-foreign-${lkg}`, sonnet, 20000);
					if (lkg === "no-lkg") dropSlot(s.session, "no last good request");
					const flushOther = () => {
						queueUserDrop(s.f, s.session);
						executeFlushCounted(s.f.db, s.session);
					};
					let gate = 0;
					const original = rec.raiseRewriteEpoch;
					const spy = atRaise
						? spyOn(rec, "raiseRewriteEpoch").mockImplementation(((
								...a: Parameters<typeof original>
							) => {
								if (gate++ === 0) flushOther();
								return original(...a);
							}) as never)
						: undefined;
					if (!atRaise) flushOther();
					const p = await capturePass(s.f, 92, s.history, sonnet);
					spy?.mockRestore();
					return {
						gate,
						threw: p.threw,
						sigs: sigsOf(p.out),
						served: p.out !== null,
					};
				} finally {
					runCleanups();
				}
			};
			const before = await run(false);
			const atRaise = await run(true);
			expect(atRaise.gate).toBeGreaterThan(0);
			expect(atRaise.threw).toBe("");
			expect(atRaise.served).toBe(true);
			expect(atRaise.sigs).toEqual(before.sigs);
		}, 60_000);

// Another process stores a new history head (and raises as another writer) at
// a permitted pass's own raise. The pass strips, but it does not carry that
// head, so it must not settle the other raise: the next pass rebuilds.
for (const host of HOSTS)
	for (const shape of ["tool-step", "completed-turn"] as const)
		test(`${host}: a foreign head at the permission raise stays owed (${shape})`, async () => {
			try {
				const s = await setup(
					host,
					`u3-foreign-head-${shape}`,
					opus,
					20000,
					shape === "completed-turn",
				);
				const original = rec.raiseRewriteEpoch;
				let gate = 0;
				const spy = spyOn(rec, "raiseRewriteEpoch").mockImplementation(((
					...a: Parameters<typeof original>
				) => {
					if (gate++ === 0 && a[2] === true) {
						const head = rec.readStoredHead(s.f.db, s.session);
						writeSessionRenderCache(
							s.f.db,
							s.session,
							"cached_m1_bytes",
							Buffer.from(`${head.m1 ?? ""}\n<foreign-process-note/>`),
						);
						original(a[0], a[1], false);
					}
					return original(...a);
				}) as never);
				const p = await capturePass(s.f, 92, s.history, opus);
				spy.mockRestore();
				expect(gate).toBeGreaterThan(0);
				expect(p.out).not.toBeNull();
				expect(rec.readUnservedRewrite(s.f.db, s.session).owed).toBe(true);
				// The provider answers the gated request with a new signed step.
				const sig2 = `${s.sig}-2`;
				const birth2 = p.out ?? [];
				s.history.push(
					assistantMessage("", ++stamp, {
						api: opus.api,
						provider: opus.provider,
						model: opus.id,
						stopReason: "toolUse",
						usage: heavyReasoningUsage(20000),
						content: [
							{ type: "thinking", thinking: "step 2", thinkingSignature: sig2 },
							{
								type: "toolCall",
								id: "u3-call-2",
								name: "bash",
								arguments: { command: "seq 2" },
							},
						],
					}) as Message,
				);
				s.history.push({
					...(toolResultMessage(
						"u3-call-2",
						`2\n${"output line for the probe\n".repeat(30)}`,
						++stamp,
					) as Message),
					toolName: "bash",
				} as Message);
				const next = await capturePass(s.f, 30, s.history, opus);
				const after = await capturePass(s.f, 30, s.history, opus);
				expect(next.bust).toBe(true);
				expect(gaProblem(birth2, next.out, sig2)).toBeNull();
				expect(gaProblem(birth2, after.out, sig2)).toBeNull();
				expect(rec.readUnservedRewrite(s.f.db, s.session).owed).toBe(false);
			} finally {
				runCleanups();
			}
		}, 60_000);

// A permitted pass that does not hold (the kept signed block is a completed
// turn): a memory was added and a pass deferred once, then the pass at 82% or 94%
// meets a busy store at the head's counter write inside the m[1] soft-refresh
// transaction. The refresh rolls back and the head the request sends is
// rendered without being saved, so it differs from the served head and the
// kept thinking must go.
for (const host of HOSTS)
	for (const usage of [82, 94])
		test(`${host}: a permitted unheld pass whose head write meets a busy store keeps no thinking behind a changed head (${usage}%)`, async () => {
			try {
				const s = await setup(
					host,
					`u4-perm-unheld-${usage}`,
					opus,
					1600,
					true,
				);
				const deferred = await capturePass(s.f, 0, s.history, opus);
				expect(deferred.out).not.toBeNull();
				const firstId = `entry-${s.history[0]?.timestamp}`;
				appendCompartments(s.f.db, s.session, [
					{
						sequence: 0,
						startMessage: 1,
						endMessage: 1,
						startMessageId: firstId,
						endMessageId: firstId,
						title: "Newly published history",
						content: "The first user message requested a repository review.",
					},
				]);
				signalPiHistoryRefresh(s.session);
				// The fault hits the first counter write made inside a head write.
				let inHead = 0;
				let headRaises = 0;
				const headOriginal = rec.raiseForHeadWrite;
				const raiseOriginal = rec.raiseRewriteEpoch;
				const headSpy = spyOn(rec, "raiseForHeadWrite").mockImplementation(((
					...a: Parameters<typeof headOriginal>
				) => {
					inHead++;
					try {
						return headOriginal(...a);
					} finally {
						inHead--;
					}
				}) as never);
				const raiseSpy = spyOn(rec, "raiseRewriteEpoch").mockImplementation(((
					...a: Parameters<typeof raiseOriginal>
				) => {
					if (inHead > 0 && headRaises++ === 0)
						throw new Error("SQLITE_BUSY: the head's counter write");
					return raiseOriginal(...a);
				}) as never);
				const p = await capturePass(s.f, usage, s.history, opus);
				raiseSpy.mockRestore();
				headSpy.mockRestore();
				const next = await capturePass(s.f, usage, s.history, opus);
				expect(headRaises).toBeGreaterThan(0);
				expect(p.threw).toBe("");
				expect(
					gaProblem(s.birth, p.out, s.sig),
					JSON.stringify({
						birth: s.birth.slice(0, 2),
						head: p.out?.slice(0, 2),
						logs: p.logs.session.filter((line) =>
							/head|thinking|prefix|recovery|compartment/.test(line),
						),
					}),
				).toBeNull();
				expect(gaProblem(s.birth, next.out, s.sig)).toBeNull();
			} finally {
				runCleanups();
			}
		}, 60_000);

// The same permitted pass without the busy store: the head change is saved,
// the pass's own lanes remove the thinking behind it, and the final head
// check stays silent (no second removal, no extra rewrite declaration).
for (const host of HOSTS)
	for (const usage of [0, 82])
		test(`${host}: a permitted unheld pass whose head change is saved is left to its own lanes (${usage}%)`, async () => {
			try {
				const s = await setup(host, `u4-saved-head-${usage}`, opus, 1600, true);
				changeMemory(s.f, s.session, "a directive for the permitted pass");
				const p = await capturePass(s.f, usage, s.history, opus);
				expect(p.threw).toBe("");
				expect(p.permitted).toBe(true);
				expect(
					p.logs.session.some((l) => /history head sent differs/.test(l)),
				).toBe(false);
				expect(gaProblem(s.birth, p.out, s.sig)).toBeNull();
			} finally {
				runCleanups();
			}
		}, 60_000);

// A pass without rebuild permission and without a hold (the kept signed block
// is a completed turn) on a session whose saved-change counters cannot be
// read, so no saved-change record requires the pass to rebuild. Another
// writer has stored a new history head, which this pass replays as it stands
// in the store. The head it sends is the stored head, yet no served request
// has carried it: only the final head check stands between the kept thinking
// and the changed bytes, so its skip for a saved head must stay limited to
// permitted passes.
for (const host of HOSTS)
	test(`${host}: an unpermitted unheld pass sending a stored head no request served keeps no thinking behind it`, async () => {
		try {
			const s = await setup(host, "m6-unread-head", opus, 1600, true);
			const madeUnreadable = updateReplayDocument(s.f.db, s.session, (doc) => {
				Object.assign(doc, { version: 2, rewriteEpoch: "not a counter" });
				return true;
			});
			expect(madeUnreadable).toBe(true);
			expect(rec.readUnservedRewrite(s.f.db, s.session).readable).toBe(false);
			const head = rec.readStoredHead(s.f.db, s.session);
			writeSessionRenderCache(
				s.f.db,
				s.session,
				"cached_m1_bytes",
				Buffer.from(`${head.m1 ?? ""}\n<foreign-process-note/>`),
			);
			const p = await capturePass(s.f, 0, s.history, opus);
			expect(p.threw).toBe("");
			expect(p.out).not.toBeNull();
			// The request sends the stored head, the one no request served.
			expect(JSON.stringify(p.out)).toContain("<foreign-process-note/>");
			expect(gaProblem(s.birth, p.out, s.sig)).toBeNull();
			expect(sigsOf(p.out)).not.toContain(s.sig);
			expect(
				p.logs.session.some((l) => /history head sent differs/.test(l)),
			).toBe(true);
		} finally {
			runCleanups();
		}
	}, 60_000);
