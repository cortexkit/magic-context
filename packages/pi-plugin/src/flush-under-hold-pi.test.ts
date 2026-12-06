// A /ctx-flush that dropped something saves its drops when the command runs,
// and every pass renders the stored drops, held or not. On a model whose
// signed thinking is bound to the bytes in front of it, the pass that carries
// the flush therefore cannot keep that thinking: it is not held, it removes
// every kept signed block in the same request and reports the rewrite. The
// request after it is a plain cache hit. A flush that dropped nothing changes
// no byte and keeps the hold.
import { afterEach, describe, expect, test } from "bun:test";
import {
	getTagsBySession,
	queuePendingOp,
} from "@magic-context/core/features/magic-context/storage";
import { updateReplayDocument } from "@magic-context/core/features/magic-context/storage-replay-document";
import {
	raiseRewriteEpoch,
	readUnservedRewrite,
} from "@magic-context/core/features/magic-context/storage-unserved-rewrite";
import { dropSlot } from "@magic-context/core/hooks/magic-context/lkg-slot";
import {
	arc,
	argsOf,
	CALL,
	fixture,
	type Message,
	opus,
	resultOf,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import {
	assistantMessage,
	heavyReasoningUsage,
	toolResultMessage,
	userMessage,
} from "./test-utils.test";

afterEach(runCleanups);

const code = "const activeCode = 1;\n".repeat(200);
const signature = `signed-over:${code}`;
type Kind = "text" | "tool" | "both";
type Fixture = ReturnType<typeof fixture>;

const hasSignedThinking = (messages: Message[]) =>
	messages.some(
		(message) =>
			message.role === "assistant" &&
			Array.isArray(message.content) &&
			(message.content as Message[]).some(
				(part) => part.type === "thinking" || part.type === "redacted_thinking",
			),
	);

function heldSession(name: string, omp: boolean, direct: boolean) {
	const sid = `flush-hold-${name}-${omp ? "omp" : "pi"}-${direct ? "direct" : "gateway"}`;
	const model = direct ? opus : { ...opus, provider: "claude-gateway" };
	const opening = [
		userMessage("run", 1) as Message,
		...arc({ model, input: code }),
	];
	// Heavy signed reasoning on a tool loop that is still open: the passes
	// after it are held.
	const openTurn = [
		...opening,
		assistantMessage("next step", 4, {
			api: model.api,
			provider: model.provider,
			model: model.id,
			usage: heavyReasoningUsage(),
			content: [
				{
					type: "thinking",
					thinking: "reasoning over the active call",
					thinkingSignature: signature,
				},
				{
					type: "toolCall",
					id: "call-b|fc-b",
					name: "codemode",
					arguments: { code: "b" },
				},
			],
		}) as Message,
		toolResultMessage("call-b|fc-b", "result b", 5) as Message,
	];
	const f = fixture(sid, opening, model, {}, omp);
	return { f, sid, model, opening, openTurn };
}

const bust = (f: Fixture) =>
	(f.results.at(-1) as { bustedThisPass?: boolean } | undefined)
		?.bustedThisPass;

/** Warm the session and serve one held pass; returns that held request. */
async function warmHeld(s: ReturnType<typeof heldSession>) {
	await s.f.pass(10);
	await s.f.pass(10, s.openTurn);
	const held = await s.f.pass(10, s.openTurn);
	expect(s.f.permitted()).toBe(false);
	expect(JSON.stringify(held)).toContain(JSON.stringify(signature));
	return held;
}

function queue(s: ReturnType<typeof heldSession>, kind: Kind) {
	const messageTag = getTagsBySession(s.f.db, s.sid).find(
		(row) => row.type === "message" && row.messageId.startsWith("entry-1"),
	);
	if (!messageTag) throw new Error("missing message tag");
	const tags: { text?: number; tool?: number } = {};
	if (kind !== "tool") {
		queuePendingOp(s.f.db, s.sid, messageTag.tagNumber, "drop");
		tags.text = messageTag.tagNumber;
	}
	if (kind !== "text") {
		queuePendingOp(s.f.db, s.sid, s.f.tag().tagNumber, "drop");
		tags.tool = s.f.tag().tagNumber;
	}
	return tags;
}

function expectFlushRendered(
	request: Message[],
	tags: { text?: number; tool?: number },
	direct: boolean,
) {
	expect(hasSignedThinking(request)).toBe(false);
	if (tags.text !== undefined)
		expect(JSON.stringify(request)).toContain(`[dropped §${tags.text}§]`);
	if (tags.tool !== undefined) {
		const placeholder = `[dropped §${tags.tool}§]`;
		// The call keeps its real arguments, except on Anthropic's own API,
		// where nothing is decided and the marker stays.
		expect(argsOf(request)).toEqual(
			direct ? { dropped: placeholder } : { code },
		);
		expect(resultOf(request, CALL)).toEqual([
			{ type: "text", text: placeholder },
		]);
	}
}

describe("a /ctx-flush under a signed-thinking hold (Pi, Oh My Pi)", () => {
	for (const omp of [false, true])
		for (const direct of [false, true]) {
			const label = `${omp ? "Oh My Pi" : "Pi"}, ${direct ? "Anthropic's own API" : "Claude gateway"}`;
			for (const kind of ["text", "tool", "both"] as Kind[])
				test(`${label}, ${kind} drop: the flush pass rebuilds without signed thinking and reports it; the next pass is a cache hit`, async () => {
					const s = heldSession(kind, omp, direct);
					await warmHeld(s);
					const tags = queue(s, kind);
					await s.f.flush();
					const first = await s.f.pass(10, s.openTurn);
					expect(s.f.permitted()).toBe(true);
					expect(bust(s.f)).toBe(true);
					expectFlushRendered(first, tags, direct);
					const second = await s.f.pass(10, s.openTurn);
					expect(bust(s.f)).toBe(false);
					expect(JSON.stringify(second)).toBe(JSON.stringify(first));
					expect(readUnservedRewrite(s.f.db, s.sid).owed).toBe(false);
				});

			test(`${label}: a flush that dropped nothing keeps the hold`, async () => {
				const s = heldSession("empty", omp, direct);
				const held = await warmHeld(s);
				await s.f.flush();
				const after = await s.f.pass(10, s.openTurn);
				expect(s.f.permitted()).toBe(false);
				expect(bust(s.f)).toBe(false);
				expect(JSON.stringify(after)).toBe(JSON.stringify(held));
			});

			test(`${label}: with a saved-change record that cannot be read, the flush pass still rebuilds`, async () => {
				const s = heldSession("unreadable", omp, direct);
				await warmHeld(s);
				// The owed rebuild neither consults nor writes such a document, so
				// only the flush itself can lift the hold here.
				expect(
					updateReplayDocument(s.f.db, s.sid, (doc) => {
						doc.version = 2;
						doc.rewriteEpoch = "not a number";
						return true;
					}),
				).toBe(true);
				const tags = queue(s, "both");
				await s.f.flush();
				const first = await s.f.pass(10, s.openTurn);
				expect(s.f.permitted()).toBe(true);
				expect(bust(s.f)).toBe(true);
				expectFlushRendered(first, tags, direct);
				const second = await s.f.pass(10, s.openTurn);
				expect(bust(s.f)).toBe(false);
				expect(JSON.stringify(second)).toBe(JSON.stringify(first));
			});

			test(`${label}: a flush that dropped nothing does not hold back an older saved change`, async () => {
				const s = heldSession("empty-debt", omp, direct);
				await warmHeld(s);
				// An earlier rebuilding pass saved a change and was refused.
				raiseRewriteEpoch(s.f.db, s.sid);
				await s.f.flush();
				const first = await s.f.pass(10, s.openTurn);
				expect(bust(s.f)).toBe(true);
				expect(hasSignedThinking(first)).toBe(false);
				const second = await s.f.pass(10, s.openTurn);
				expect(bust(s.f)).toBe(false);
				expect(JSON.stringify(second)).toBe(JSON.stringify(first));
				expect(readUnservedRewrite(s.f.db, s.sid).owed).toBe(false);
			});

			test(`${label}: a flush, then a restart before the next request: the saved-change record makes that request the rebuild`, async () => {
				const s = heldSession("restart", omp, direct);
				await warmHeld(s);
				const tags = queue(s, "both");
				await s.f.flush();
				s.f.restart();
				const first = await s.f.pass(10, s.openTurn);
				expect(bust(s.f)).toBe(true);
				expect(hasSignedThinking(first)).toBe(false);
				expect(JSON.stringify(first)).toContain(`[dropped §${tags.text}§]`);
				expect(resultOf(first, CALL)).toEqual([
					{ type: "text", text: `[dropped §${tags.tool}§]` },
				]);
				const second = await s.f.pass(10, s.openTurn);
				expect(bust(s.f)).toBe(false);
				expect(JSON.stringify(second)).toBe(JSON.stringify(first));
				expect(readUnservedRewrite(s.f.db, s.sid).owed).toBe(false);
			});

			for (const refusal of ["refused", "last-good replay"] as const)
				test(`${label}: the flush pass fails after its pipeline (${refusal}); the next pass rebuilds and the one after is a cache hit`, async () => {
					const s = heldSession(
						refusal === "refused" ? "refused" : "lkg",
						omp,
						direct,
					);
					const held = await warmHeld(s);
					const tags = queue(s, "both");
					await s.f.flush();
					if (refusal === "refused") dropSlot(s.sid, "test-force-refusal");
					s.f.failNextAfterPipeline();
					let replayed: Message[] | undefined;
					try {
						replayed = await s.f.pass(10, s.openTurn);
					} catch {
						replayed = undefined;
					}
					// A replay of the last good request is the last served bytes.
					if (replayed)
						expect(JSON.stringify(replayed)).toBe(JSON.stringify(held));
					const first = await s.f.pass(10, s.openTurn);
					expect(bust(s.f)).toBe(true);
					expectFlushRendered(first, tags, direct);
					const second = await s.f.pass(10, s.openTurn);
					expect(bust(s.f)).toBe(false);
					expect(JSON.stringify(second)).toBe(JSON.stringify(first));
					expect(readUnservedRewrite(s.f.db, s.sid).owed).toBe(false);
				});
		}
});

const strips = (f: Fixture, sid: string) =>
	(
		f.db
			.prepare(
				"SELECT merged_reasoning_stripped_ids AS ids FROM session_meta WHERE session_id = ?",
			)
			.get(sid) as { ids: string | null }
	).ids;

/** An Oh My Pi side turn: the session's messages plus a side question. */
const sideTurn = (messages: Message[]): Message[] => [
	...messages,
	{
		role: "developer",
		attribution: "agent",
		content:
			"<system-reminder>\nEphemeral side-channel turn; reuses current conversation context.\nTool catalog attached only to keep prompt cache warm; tools NOT available this turn.\nDo NOT emit tool calls; reply plain text only. Tool calls discarded without execution.\n</system-reminder>",
		timestamp: 50,
	} as unknown as Message,
	{
		...(userMessage("a quick side question", 51) as Message),
		attribution: "agent",
	},
];

// An Oh My Pi side turn ends in the side question, a user message, so the hold
// sees a new turn and never holds it. Unheld, it rides a live flush as it
// always has (it decides the flushed rows and saves its strip) and records
// nothing as served. The next main pass then rebuilds through the
// saved-change record. In neither order does a request show a flushed drop in
// front of signed thinking.
describe("an Oh My Pi side turn and a /ctx-flush under a signed-thinking hold", () => {
	for (const direct of [false, true])
		for (const order of ["before", "after"] as const)
			test(`${direct ? "Anthropic's own API" : "Claude gateway"}: a side turn ${order} the main pass after the flush`, async () => {
				const s = heldSession(`side-${order}`, true, direct);
				await warmHeld(s);
				const tags = queue(s, "both");
				await s.f.flush();
				const side = async () => {
					const servedBefore = readUnservedRewrite(s.f.db, s.sid).servedEpoch;
					const request = await s.f.pass(10, sideTurn(s.openTurn));
					expectFlushRendered(request, tags, direct);
					expect(s.f.tag().dropMode).toBe(direct ? "full" : "skeleton_real");
					expect(readUnservedRewrite(s.f.db, s.sid).servedEpoch).toBe(
						servedBefore,
					);
				};
				if (order === "before") {
					await side();
					// The side turn carried out the flush; nothing served it yet.
					expect(s.f.permitted()).toBe(true);
					expect(readUnservedRewrite(s.f.db, s.sid).owed).toBe(true);
				}
				const first = await s.f.pass(10, s.openTurn);
				expect(s.f.permitted()).toBe(true);
				expect(bust(s.f)).toBe(true);
				expectFlushRendered(first, tags, direct);
				expect(s.f.tag().dropMode).toBe(direct ? "full" : "skeleton_real");
				if (order === "after") await side();
				const second = await s.f.pass(10, s.openTurn);
				expect(bust(s.f)).toBe(false);
				expect(JSON.stringify(second)).toBe(JSON.stringify(first));
				expect(readUnservedRewrite(s.f.db, s.sid).owed).toBe(false);
			});
});
