/// <reference types="bun-types" />
// Generated sequences on Pi and Oh My Pi, from an independent check, and the
// targeted interleavings it found. The oracle keeps, for every signed block,
// the projection of the request served last before the provider produced it,
// and flags any later served request (main or Oh My Pi side turn) on a
// prefix-bound model that shows different non-thinking bytes in front of that
// block. The generator never states expected bytes; the seeds below once sent
// such a request.
import { expect, spyOn, test } from "bun:test";
import { insertMemory } from "@magic-context/core/features/magic-context/memory";
import { resolveProjectIdentity } from "@magic-context/core/features/magic-context/memory/project-identity";
import {
	getTagsBySession,
	queuePendingOp,
} from "@magic-context/core/features/magic-context/storage";
import { bumpProjectMemoryEpoch } from "@magic-context/core/features/magic-context/storage-project-state";
import * as savedChangeRecord from "@magic-context/core/features/magic-context/storage-unserved-rewrite";
import { executeFlushCounted } from "@magic-context/core/hooks/magic-context/execute-flush";
import { dropSlot } from "@magic-context/core/hooks/magic-context/lkg-slot";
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

let stamp = 10_000;
const tick = () => ++stamp;
const unbound = {
	...opus,
	id: "claude-sonnet-4-5",
	name: "claude-sonnet-4-5",
} as typeof opus;
function rng(seed: number) {
	let s = (seed * 2654435761) >>> 0 || 1;
	return () => {
		s ^= s << 13;
		s >>>= 0;
		s ^= s >>> 17;
		s ^= s << 5;
		s >>>= 0;
		return s / 4294967296;
	};
}
const THINK = ["thinking", "redactedThinking", "redacted_thinking"];
function projected(message: Message): unknown {
	const content = message.content;
	const parts =
		typeof content === "string"
			? [{ type: "text", text: content }]
			: Array.isArray(content)
				? content
				: [];
	return {
		role: message.role,
		toolCallId: message.toolCallId,
		parts: (parts as Message[]).filter((p) => !THINK.includes(String(p.type))),
	};
}
function signaturesIn(message: Message): string[] {
	if (message.role !== "assistant" || !Array.isArray(message.content))
		return [];
	return (message.content as Message[])
		.filter((p) => typeof p.thinkingSignature === "string")
		.map((p) => String(p.thinkingSignature));
}
type Refusal =
	| "none"
	| "late"
	| "late-nolkg"
	| "head"
	| "raise-throws"
	| "cas-lost";
const REFUSALS: Refusal[] = [
	"late",
	"late-nolkg",
	"head",
	"raise-throws",
	"cas-lost",
];
const SKIP = new Set<string>();

async function sequence(host: "pi" | "omp", seed: number, steps: number) {
	const r = rng(seed);
	const pick = <T>(xs: readonly T[]): T => xs[Math.floor(r() * xs.length)]!;
	const session = `gen-${host}-${seed}`;
	const history: Message[] = [
		userMessage(
			`seed question ${seed}: please look at the repository and report`,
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
	const births = new Map<string, string[]>();
	const birthSigs = new Map<string, string[]>();
	const trace: string[] = [];
	const violations: string[] = [];
	let lastServed: Message[] = [];
	let model = opus;
	let usage = 0;
	let sig = 0;
	let requests = 0,
		refused = 0,
		replayed = 0,
		owedRebuilds = 0,
		owedRun = 0,
		maxOwedRun = 0,
		side = 0,
		servedOwedRun = 0,
		maxServedOwedRun = 0;
	const servedOwedRepeats: string[] = [];
	const check = (label: string, messages: Message[], to: typeof opus) => {
		if (to.id !== opus.id) return;
		messages.forEach((m, index) => {
			for (const s of signaturesIn(m)) {
				const birth = births.get(s);
				if (!birth) continue;
				const now = messages
					.slice(0, index)
					.map((x) => JSON.stringify(projected(x)));
				if (now.length !== birth.length) {
					violations.push(
						`${label}: ${s}: prefix has ${now.length} messages, birth had ${birth.length}`,
					);
					continue;
				}
				const at = now.findIndex((x, i) => x !== birth[i]);
				if (at >= 0)
					violations.push(
						`${label}: ${s}: message ${at} changed: ${birth[at]!.slice(0, 160)} -> ${now[at]!.slice(0, 160)}`,
					);
			}
		});
	};
	const project = resolveProjectIdentity(process.cwd());
	try {
		await f.pass(0, history, model);
		lastServed = await f.pass(0, history, model);
		for (let i = 0; i < steps; i++) {
			const events = r() < 0.45 ? 0 : r() < 0.7 ? 1 : 2;
			for (let e = 0; e < events; e++) {
				const ev = pick([
					"drop",
					"drop",
					"tooldrop",
					"flush",
					"flush",
					"restart",
					"restart",
					"memory",
					"usage",
					"usage",
					"usage",
					"forget",
					"clearhead",
					"model",
					"side",
				] as const);
				if (SKIP.has(ev)) continue;
				try {
					if (ev === "drop" || ev === "tooldrop") {
						const tags = getTagsBySession(f.db, session).filter(
							(t) =>
								t.type === (ev === "drop" ? "message" : "tool") &&
								t.status === "active",
						);
						if (tags.length) {
							const t = pick(tags);
							queuePendingOp(f.db, session, t.tagNumber, "drop");
							trace.push(`${i}:${ev}#${t.tagNumber}`);
						}
					} else if (ev === "flush") {
						await f.flush(model);
						trace.push(`${i}:flush`);
					} else if (ev === "restart") {
						f.restart();
						trace.push(`${i}:restart`);
					} else if (ev === "memory") {
						insertMemory(f.db, {
							projectPath: project,
							category: "USER_DIRECTIVES",
							content: `generated directive ${seed}-${i}`,
						} as never);
						if (r() < 0.6) bumpProjectMemoryEpoch(f.db, project);
						trace.push(`${i}:memory`);
					} else if (ev === "usage") {
						usage = pick([0, 0, 0, 70, 82, 90, 92] as const);
						trace.push(`${i}:usage${usage}`);
					} else if (ev === "forget") {
						dropSlot(session, "generated");
						trace.push(`${i}:forgetLkg`);
					} else if (ev === "clearhead") {
						f.forceFold();
						trace.push(`${i}:clearHead`);
					} else if (ev === "model") {
						model = model.id === opus.id ? unbound : opus;
						trace.push(`${i}:model=${model.id}`);
					} else if (ev === "side" && host === "omp") {
						const input = [
							...history,
							{
								role: "developer",
								attribution: "agent",
								content:
									"<system-reminder>\nEphemeral side-channel turn; reuses current conversation context.\nTool catalog attached only to keep prompt cache warm; tools NOT available this turn.\nDo NOT emit tool calls; reply plain text only. Tool calls discarded without execution.\n</system-reminder>",
								timestamp: tick(),
							} as unknown as Message,
							{
								...(userMessage(`side question ${i}`, tick()) as Message),
								attribution: "agent",
							} as Message,
						];
						try {
							const out = await f.pass(usage, input, model);
							side++;
							check(`side@${i}`, out, model);
							trace.push(`${i}:side served`);
						} catch {
							trace.push(`${i}:side refused`);
						}
					}
				} catch (error) {
					trace.push(
						`${i}:${ev}-threw(${String((error as Error).message).slice(0, 50)})`,
					);
				}
			}
			const refusal: Refusal = r() < 0.3 ? pick(REFUSALS) : "none";
			const spies: Array<{ mockRestore(): void }> = [];
			if (refusal === "late")
				f.failNextAfterPipeline(new Error("generated late refusal"));
			if (refusal === "late-nolkg") {
				dropSlot(session, "generated refusal");
				f.failNextAfterPipeline(new Error("generated late refusal"));
			}
			if (refusal === "head")
				spies.push(
					spyOn(savedChangeRecord, "peekHeadWriteRaise").mockImplementationOnce(
						() => {
							throw new Error("generated refusal after the head write");
						},
					),
				);
			if (refusal === "raise-throws")
				spies.push(
					spyOn(savedChangeRecord, "raiseRewriteEpoch").mockImplementationOnce(
						() => {
							throw new Error("SQLITE_BUSY: generated");
						},
					),
				);
			if (refusal === "cas-lost")
				spies.push(
					spyOn(savedChangeRecord, "raiseRewriteEpoch").mockImplementationOnce(
						() => null,
					),
				);
			const passLogs: string[] = [];
			const logSpy = spyOn(loggerModule, "sessionLog").mockImplementation(((
				...args: unknown[]
			) => {
				passLogs.push(args.slice(1).map(String).join(" "));
			}) as never);
			const resultsBefore = f.results.length;
			let out: Message[] | null = null;
			try {
				out = await f.pass(usage, history, model);
			} catch {
				out = null;
			}
			for (const spy of spies) spy.mockRestore();
			logSpy.mockRestore();
			const completed = f.results.length > resultsBefore;
			const bust = completed
				? (f.results.at(-1) as { bustedThisPass?: boolean }).bustedThisPass
				: undefined;
			const owedLine = passLogs.some((l) =>
				/saved change not yet served: rebuilding/.test(l),
			);
			const replayLine = passLogs.some(
				(l) => /lkg|last.good|replay/i.test(l) && /served|replay/i.test(l),
			);
			if (owedLine) {
				owedRebuilds++;
				owedRun++;
				maxOwedRun = Math.max(maxOwedRun, owedRun);
			} else if (out) owedRun = 0;
			const servedNormally =
				out !== null && (refusal === "none" || refusal === "cas-lost");
			if (servedNormally && owedLine) {
				servedOwedRun++;
				maxServedOwedRun = Math.max(maxServedOwedRun, servedOwedRun);
				if (servedOwedRun > 1) servedOwedRepeats.push(`${seed}@${i}`);
			} else if (servedNormally) servedOwedRun = 0;
			const isReplay =
				out !== null && refusal !== "none" && refusal !== "cas-lost";
			void replayLine;
			trace.push(
				`${i}:pass[${refusal}]@${usage} ${out ? (isReplay ? "replay?" : `served bust=${bust}`) : "REFUSED"}${owedLine ? " owed" : ""} sigs=${out ? out.flatMap(signaturesIn).join(",") : "-"}`,
			);
			if (!out) {
				refused++;
				continue;
			}
			if (isReplay) replayed++;
			requests++;
			check(`pass@${i}`, out, model);
			lastServed = out;
			const o = r();
			if (o < 0.45) {
				sig++;
				const s = `gen-sig-${seed}-${sig}`;
				if (model.id === opus.id) {
					births.set(
						s,
						lastServed.map((x) => JSON.stringify(projected(x))),
					);
					birthSigs.set(s, lastServed.flatMap(signaturesIn));
				}
				const id = `gen-call-${sig}`;
				history.push(
					assistantMessage("", tick(), {
						api: model.api,
						provider: model.provider,
						model: model.id,
						stopReason: "toolUse",
						usage: heavyReasoningUsage(pick([200, 1600, 20000] as const)),
						content: [
							{
								type: "thinking",
								thinking: `step ${sig}`,
								thinkingSignature: s,
							},
							{
								type: "toolCall",
								id,
								name: "bash",
								arguments: { command: `seq ${sig}` },
							},
						],
					}) as Message,
				);
				history.push({
					...(toolResultMessage(
						id,
						`${sig}\n${"output line for the generated tool call\n".repeat(30)}`,
						tick(),
					) as Message),
					toolName: "bash",
				} as Message);
				trace.push(`${i}:step ${s}`);
			} else if (o < 0.6) {
				sig++;
				const s = `gen-sig-${seed}-${sig}`;
				if (model.id === opus.id) {
					births.set(
						s,
						lastServed.map((x) => JSON.stringify(projected(x))),
					);
					birthSigs.set(s, lastServed.flatMap(signaturesIn));
				}
				history.push(
					assistantMessage(`answer ${i}`, tick(), {
						api: model.api,
						provider: model.provider,
						model: model.id,
						usage: heavyReasoningUsage(1600),
						content: [
							{
								type: "thinking",
								thinking: `final ${sig}`,
								thinkingSignature: s,
							},
							{ type: "text", text: `answer ${i}` },
						],
					}) as Message,
				);
				history.push(
					userMessage(
						`follow-up ${i}: continue with the next part of the task`,
						tick(),
					) as Message,
				);
				trace.push(`${i}:signed-reply ${s}+user`);
			} else if (o < 0.8) {
				history.push(
					assistantMessage(`plain answer ${i}`, tick(), {
						api: model.api,
						provider: model.provider,
						model: model.id,
					}) as Message,
				);
				history.push(
					userMessage(`follow-up ${i}: and then?`, tick()) as Message,
				);
				trace.push(`${i}:reply+user`);
			}
		}
	} finally {
		runCleanups();
	}
	return {
		host,
		seed,
		requests,
		side,
		refused,
		replayed,
		owedRebuilds,
		maxOwedRun,
		maxServedOwedRun,
		violations,
		trace,
	};
}

for (const [host, seed] of [
	["pi", 347],
	["omp", 347],
	["pi", 378],
	["omp", 378],
	["pi", 138],
	["omp", 138],
	// A switch back onto a prefix-bound model after a head change served on
	// a model that is not.
	["pi", 24],
] as const)
	test(`${host} seed ${seed}: no served request shows changed bytes in front of kept thinking`, async () => {
		const result = await sequence(host, seed, 30);
		expect(result.requests).toBeGreaterThan(0);
		expect(result.violations, result.trace.join("\n")).toEqual([]);
	}, 60_000);

const projectedText = (message: Message) => {
	const content = message.content;
	const parts =
		typeof content === "string"
			? [{ type: "text", text: content }]
			: Array.isArray(content)
				? content
				: [];
	return JSON.stringify({
		role: message.role,
		toolCallId: message.toolCallId,
		parts: (parts as Message[]).filter((p) => !THINK.includes(String(p.type))),
	});
};
const sigs = (messages: Message[]) =>
	messages.flatMap((m) =>
		(Array.isArray(m.content) ? (m.content as Message[]) : [])
			.filter((p) => typeof p.thinkingSignature === "string")
			.map((p) => String(p.thinkingSignature)),
	);
function problem(birth: Message[], now: Message[], sig: string): string | null {
	const index = now.findIndex(
		(m) =>
			Array.isArray(m.content) &&
			(m.content as Message[]).some((p) => p.thinkingSignature === sig),
	);
	if (index < 0) return null;
	const a = birth.map(projectedText);
	const b = now.slice(0, index).map(projectedText);
	if (a.length !== b.length)
		return `${sig}: prefix has ${b.length} messages, birth had ${a.length}`;
	const at = a.findIndex((x, i) => x !== b[i]);
	return at < 0
		? null
		: `${sig}: message ${at} changed: ${a[at]!.slice(0, 200)} -> ${b[at]!.slice(0, 200)}`;
}
const step = (n: number): Message[] => [
	assistantMessage("", tick(), {
		api: opus.api,
		provider: opus.provider,
		model: opus.id,
		stopReason: "toolUse",
		usage: heavyReasoningUsage(1600),
		content: [
			{
				type: "thinking",
				thinking: `step ${n}`,
				thinkingSignature: `check2-sig-${n}`,
			},
			{
				type: "toolCall",
				id: `check2-call-${n}`,
				name: "bash",
				arguments: { command: `seq ${n}` },
			},
		],
	}) as Message,
	{
		...(toolResultMessage(
			`check2-call-${n}`,
			`${n}\n${"tool output line\n".repeat(30)}`,
			tick(),
		) as Message),
		toolName: "bash",
	} as Message,
];

// Only the force band: a pass whose permission comes from an empty flush
// never reaches its own raise with the gate (the flush itself rides it).
for (const host of ["pi", "omp"] as const)
	for (const where of ["another process", "this process"] as const)
		for (const permission of ["force"] as const)
			test(`${host}: a /ctx-flush from ${where} that lands just before a permitted (${permission}) pass's own raise is not settled by it`, async () => {
				const session = `rule-t-flush-mid-${host}-${where.replace(" ", "-")}-${permission}`;
				const first = userMessage(
					"PLAIN DROP SOURCE with enough words to be tagged",
					tick(),
				) as Message;
				const history: Message[] = [first];
				const f = fixture(
					session,
					history,
					opus,
					{ protectedTags: 0, heuristics: {} },
					host === "omp",
				);
				try {
					await f.pass(0, history);
					const birth1 = await f.pass(0, history);
					history.push(...step(1));
					const warm = await f.pass(0, history);
					expect(sigs(warm)).toEqual(["check2-sig-1"]);
					const target = getTagsBySession(f.db, session).find(
						(row) =>
							row.type === "message" &&
							row.messageId.startsWith(`entry-${first.timestamp}`),
					);
					if (!target) throw new Error("no tag for the first user message");
					const original = savedChangeRecord.raiseRewriteEpoch;
					let gateRan = 0;
					const gate = spyOn(
						savedChangeRecord,
						"raiseRewriteEpoch",
					).mockImplementation(((...args: Parameters<typeof original>) => {
						if (gateRan++ === 0) {
							queuePendingOp(f.db, session, target.tagNumber, "drop");
							if (where === "another process")
								executeFlushCounted(f.db, session);
							else void f.flush();
						}
						return original(...args);
					}) as never);
					const counters = () =>
						savedChangeRecord.readUnservedRewrite(f.db, session);
					const before = counters();
					let during: Message[] | null = null;
					if (permission === "empty-flush") await f.flush();
					try {
						during = await f.pass(permission === "force" ? 92 : 0, history);
					} catch {
						during = null;
					} finally {
						gate.mockRestore();
					}
					const afterPass = counters();
					const birth2 = during ?? warm;
					history.push(...step(2));
					const next = await f.pass(0, history);
					const following = await f.pass(0, history);
					const drop = `[dropped §${target.tagNumber}§]`;
					const problems = [
						...[next, following].flatMap((r) => [
							problem(birth1, r, "check2-sig-1"),
							problem(birth2, r, "check2-sig-2"),
						]),
					].filter(Boolean);
					const record = {
						host,
						where,
						permission,
						gateRan,
						target: target.tagNumber,
						before,
						afterPass,
						duringServed: during !== null,
						duringShowsDrop: JSON.stringify(during ?? []).includes(drop),
						duringSigs: during ? sigs(during) : null,
						nextShowsDrop: JSON.stringify(next).includes(drop),
						nextSigs: sigs(next),
						followingSigs: sigs(following),
						end: counters(),
						problems,
					};
					expect(gateRan, JSON.stringify(record)).toBeGreaterThan(0);
					expect(problems, JSON.stringify(record)).toEqual([]);
					// A served gated pass is the flush's owed rebuild: no kept thinking.
					if (during) expect(sigs(during)).toEqual([]);
				} finally {
					runCleanups();
				}
			}, 30_000);

// Lets every compare-and-swap of a replay-document write lose for the
// duration of `run`, as other writers of the document winning every race would.
function withLostReplayCas<T>(
	db: ReturnType<typeof fixture>["db"],
	run: () => T,
): T {
	const prepare = db.prepare.bind(db);
	db.prepare = ((sql: string) => {
		const statement = prepare(sql);
		if (
			!/SET trailing_blank_decisions = \? WHERE session_id = \? AND trailing_blank_decisions IS \?/.test(
				sql,
			)
		)
			return statement;
		return new Proxy(statement, {
			get: (target, key) =>
				key === "run"
					? () => ({ changes: 0, lastInsertRowid: 0 })
					: Reflect.get(target, key),
		});
	}) as typeof db.prepare;
	try {
		return run();
	} finally {
		db.prepare = prepare as typeof db.prepare;
	}
}

for (const host of ["pi", "omp"] as const)
	test(`${host}: a permission raise that loses every compare-and-swap ends the pass before any lane saves`, async () => {
		const session = `rule-t-cas-${host}`;
		const first = userMessage(
			"PLAIN DROP SOURCE with enough words to be tagged",
			tick(),
		) as Message;
		const history: Message[] = [first];
		const f = fixture(
			session,
			history,
			opus,
			{ protectedTags: 0, heuristics: {} },
			host === "omp",
		);
		try {
			await f.pass(0, history);
			const birth1 = await f.pass(0, history);
			history.push(...step(1));
			await f.pass(0, history);
			const target = getTagsBySession(f.db, session).find(
				(row) =>
					row.type === "message" &&
					row.messageId.startsWith(`entry-${first.timestamp}`),
			);
			if (!target) throw new Error("no tag");
			queuePendingOp(f.db, session, target.tagNumber, "drop");
			dropSlot(session, "no last good request");
			const original = savedChangeRecord.raiseRewriteEpoch;
			let lostRaise = 0;
			const lost = spyOn(
				savedChangeRecord,
				"raiseRewriteEpoch",
			).mockImplementationOnce(((...args: Parameters<typeof original>) => {
				lostRaise++;
				return withLostReplayCas(f.db, () => original(...args));
			}) as never);
			let refused = false;
			try {
				await f.pass(90, history);
			} catch {
				refused = true;
			} finally {
				lost.mockRestore();
			}
			expect(lostRaise).toBe(1);
			expect(refused).toBe(true);
			// Nothing after the raise ran: the queued drop is still queued.
			expect(
				getTagsBySession(f.db, session).some((t) => t.status === "dropped"),
			).toBe(false);
			const next = await f.pass(0, history);
			expect([problem(birth1, next, "check2-sig-1")].filter(Boolean)).toEqual(
				[],
			);
		} finally {
			runCleanups();
		}
	}, 30_000);

// A model whose thinking is not bound to the bytes in front of it never acts
// on the record, so a lost raise there changes nothing: the pass goes on as
// before, with the same request as a pass whose raise was written.
for (const host of ["pi", "omp"] as const)
	test(`${host}: on a model that is not prefix-bound a lost permission raise lets the pass go on`, async () => {
		const run = async (loseRaise: boolean) => {
			stamp = 70_000;
			const session = `rule-t-cas-unbound-${host}`;
			const first = userMessage(
				"PLAIN DROP SOURCE with enough words to be tagged",
				tick(),
			) as Message;
			const history: Message[] = [first];
			const f = fixture(
				session,
				history,
				unbound,
				{ protectedTags: 0, heuristics: {} },
				host === "omp",
			);
			try {
				await f.pass(0, history, unbound);
				await f.pass(0, history, unbound);
				history.push(...step(1));
				await f.pass(0, history, unbound);
				const target = getTagsBySession(f.db, session).find(
					(row) =>
						row.type === "message" &&
						row.messageId.startsWith(`entry-${first.timestamp}`),
				);
				if (!target) throw new Error("no tag");
				queuePendingOp(f.db, session, target.tagNumber, "drop");
				const before = savedChangeRecord.readUnservedRewrite(
					f.db,
					session,
				).rewriteEpoch;
				const original = savedChangeRecord.raiseRewriteEpoch;
				const lost = loseRaise
					? spyOn(
							savedChangeRecord,
							"raiseRewriteEpoch",
						).mockImplementationOnce(((...args: Parameters<typeof original>) =>
							withLostReplayCas(f.db, () => original(...args))) as never)
					: undefined;
				let served: Message[];
				try {
					served = await f.pass(90, history, unbound);
				} finally {
					lost?.mockRestore();
				}
				return {
					messages: JSON.stringify(served),
					dropped: getTagsBySession(f.db, session).some(
						(t) => t.status === "dropped",
					),
					raised:
						savedChangeRecord.readUnservedRewrite(f.db, session).rewriteEpoch >
						before,
				};
			} finally {
				runCleanups();
			}
		};
		const written = await run(false);
		const lostRun = await run(true);
		expect(lostRun.messages).toBe(written.messages);
		expect(lostRun.dropped).toBe(true);
		expect(written.raised).toBe(true);
		expect(lostRun.raised).toBe(false);
	}, 30_000);
