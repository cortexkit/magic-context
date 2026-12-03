import { afterEach, describe, expect, it } from "bun:test";
import { saveNativeToolInputs } from "@magic-context/core/features/magic-context/storage-native-replay";
import { updateReplayDocument } from "@magic-context/core/features/magic-context/storage-replay-document";
import {
	readSessionMetaCollection,
	writeSessionMetaCollection,
} from "@magic-context/core/features/magic-context/storage-session-collections";
import {
	arc,
	argsOf,
	CALL,
	codex,
	fixture,
	INPUT,
	type Message,
	type Model,
	marker,
	nativeItem,
	opus,
	resultOf,
	router,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import { NATIVE_TOOL_REMOVAL_MARKER } from "./native-replay-pi";
import { handlePiProviderFailure } from "./provider-error-recovery-pi";
import { assistantMessage, userMessage } from "./test-utils.test";

afterEach(runCleanups);

// A dropped call whose `full` row must stay in the request (the model keeps
// tool pairs beside its reasoning, or the call ends the request) is sent with
// the arguments the model wrote when a removal of its pair is recorded: an
// earlier pass removed it on a model that allowed it. Without that record it
// keeps the `{"dropped": …}` marker it has carried since it was dropped.

const LARGE = "const big = 1;\n".repeat(400);
const hosts = [false, true] as const;
const kinds = [false, true] as const;
const label = (omp: boolean, custom: boolean) =>
	`${omp ? "Oh My Pi" : "Pi"}, ${custom ? "custom" : "function"} call`;

const realArgs = (custom: boolean, input = INPUT) =>
	custom ? { input } : { code: input };
/** The call's native input: function arguments or custom input. */
function nativeInput(messages: Message[], custom: boolean) {
	const item = nativeItem(messages);
	return custom ? item?.input : item?.arguments;
}
const realNative = (custom: boolean, input = INPUT) =>
	custom ? input : JSON.stringify({ code: input });

/** A Codex session whose call sits beside its reasoning, with turns after it. */
function codexSession(sessionId: string, omp: boolean, custom: boolean) {
	return fixture(
		sessionId,
		[
			userMessage("run", 1) as Message,
			...arc({ model: codex, withNative: true, custom }),
			userMessage("next", 4) as Message,
		],
		codex,
		{},
		omp,
	);
}

describe("a full drop whose removal is recorded, on a model that keeps the pair", () => {
	for (const omp of hosts)
		for (const custom of kinds) {
			it(`is sent with the arguments the model wrote, in its message and its native item, on every pass (${label(omp, custom)})`, async () => {
				const f = codexSession(`recorded-${omp}-${custom}`, omp, custom);
				await f.pass();
				const tag = f.dropRemoved();
				// Removed while the model allows it.
				expect(argsOf(await f.pass())).toBeUndefined();

				const first = await f.pass(0, undefined, router);
				expect(argsOf(first)).toEqual(realArgs(custom));
				expect(resultOf(first)).toEqual([
					{ type: "text", text: marker(tag).dropped },
				]);
				expect(nativeInput(first, custom)).toBe(realNative(custom));
				// The row stays a removal, so a model that can remove it still does.
				expect(f.tag().dropMode).toBe("full");
				expect(f.records()).toEqual([[CALL, NATIVE_TOOL_REMOVAL_MARKER]]);

				const deferred = await f.pass(0, undefined, router);
				expect(f.permitted()).toBe(false);
				expect(JSON.stringify(deferred)).toBe(JSON.stringify(first));
				const rebuilt = await f.pass(90, undefined, router);
				expect(f.permitted()).toBe(true);
				expect(argsOf(rebuilt)).toEqual(realArgs(custom));
				expect(nativeInput(rebuilt, custom)).toBe(realNative(custom));
				const settled = await f.pass(0, undefined, router);
				f.restart();
				expect(JSON.stringify(await f.pass(0, undefined, router))).toBe(
					JSON.stringify(settled),
				);

				expect(argsOf(await f.pass(0, undefined, codex))).toBeUndefined();
				expect(argsOf(await f.pass(0, undefined, router))).toEqual(
					realArgs(custom),
				);
			});

			it(`is sent the same way on the next pass of any kind after an upgrade, and the same on every pass after (${label(omp, custom)})`, async () => {
				// The store as an older release leaves a session that served this
				// call with the marker on this model: a recorded removal and a
				// `full` row. The first pass is one without rebuild permission.
				const raw = [
					userMessage("run", 1) as Message,
					...arc({ model: codex, withNative: true, custom }),
					userMessage("next", 4) as Message,
				];
				const f = fixture(
					`recorded-upgrade-${omp}-${custom}`,
					raw,
					router,
					{},
					omp,
				);
				await f.pass();
				f.dropRemoved();
				const next = await f.pass();
				expect(f.permitted()).toBe(false);
				expect(argsOf(next)).toEqual(realArgs(custom));
				expect(nativeInput(next, custom)).toBe(realNative(custom));
				expect(JSON.stringify(await f.pass())).toBe(JSON.stringify(next));
			});

			it(`is rendered the same way when a failed pass falls back to the saved request (${label(omp, custom)})`, async () => {
				// The saved request predates the drop, so the fallback applies the
				// stored drop to it for the first time.
				const raw = [
					userMessage("run", 1) as Message,
					...arc({ model: codex, withNative: true, custom }),
					userMessage("next", 4) as Message,
				];
				const f = fixture(
					`recorded-recovery-${omp}-${custom}`,
					raw,
					router,
					{},
					omp,
				);
				await f.pass();
				await f.pass();
				const tag = f.dropRemoved();
				f.failNextAfterPipeline();
				const recovered = await f.pass();
				expect(f.logs.join("\n")).toContain("LKG replay served");
				expect(argsOf(recovered)).toEqual(realArgs(custom));
				expect(resultOf(recovered)).toEqual([
					{ type: "text", text: marker(tag).dropped },
				]);
			});
		}
});

describe("a full drop without a recorded removal", () => {
	for (const omp of hosts)
		for (const custom of kinds)
			it(`keeps the marker it has carried since it was dropped (${label(omp, custom)})`, async () => {
				const raw = [
					userMessage("run", 1) as Message,
					...arc({ model: codex, withNative: true, custom }),
					userMessage("next", 4) as Message,
				];
				const f = fixture(`unrecorded-${omp}-${custom}`, raw, router, {}, omp);
				await f.pass();
				// As `/ctx-flush` leaves a queued drop: `full`, never removed.
				const tag = f.setDropped(CALL, "full");
				const first = await f.pass(90);
				expect(argsOf(first)).toEqual(marker(tag));
				expect(new Map(f.records()).get(CALL)).not.toBe(
					NATIVE_TOOL_REMOVAL_MARKER,
				);
				const deferred = await f.pass();
				expect(f.permitted()).toBe(false);
				expect(JSON.stringify(deferred)).toBe(JSON.stringify(first));
			});
});

describe("a full drop kept because its removal would end the request", () => {
	for (const omp of hosts)
		for (const custom of kinds)
			it(`has a native item that matches its arguments from the pass that records the removal on (${label(omp, custom)})`, async () => {
				const f = fixture(
					`recorded-end-${omp}-${custom}`,
					[
						userMessage("run", 1) as Message,
						...arc({
							model: codex,
							withNative: true,
							thinking: false,
							custom,
							input: LARGE,
						}),
					],
					codex,
					{ protectedTags: 0 },
					omp,
				);
				await f.pass();
				f.setDropped(CALL, "full");
				await f.pass();
				expect(f.records()).toEqual([]);
				// The pass that may rebuild records the removal and then keeps the
				// call, because removing it would end the request on its turn.
				const recorded = await f.pass(90);
				expect(f.permitted()).toBe(true);
				expect(f.records()).toEqual([[CALL, NATIVE_TOOL_REMOVAL_MARKER]]);
				expect(argsOf(recorded)).toEqual(realArgs(custom, LARGE));
				expect(nativeInput(recorded, custom)).toBe(realNative(custom, LARGE));
				const deferred = await f.pass();
				expect(f.permitted()).toBe(false);
				expect(JSON.stringify(deferred)).toBe(JSON.stringify(recorded));
			});
});

describe("removal records that cannot be read", () => {
	for (const omp of hosts)
		it(`leave the marker, as before, and refuse nothing (${omp ? "Oh My Pi" : "Pi"})`, async () => {
			const raw = [
				userMessage("run", 1) as Message,
				...arc({ model: codex, withNative: true }),
				userMessage("next", 4) as Message,
			];
			const sessionId = `recorded-unreadable-${omp}`;
			const f = fixture(sessionId, raw, router, {}, omp);
			await f.pass();
			const tag = f.dropRemoved();
			updateReplayDocument(f.db, sessionId, (doc) => {
				(doc.piNative as Record<string, unknown>).toolInputs = "malformed";
				return true;
			});
			const served = await f.pass();
			expect(argsOf(served)).toEqual(marker(tag));
			expect(JSON.stringify(await f.pass(90))).toContain("[dropped");
		});
});

/** The session's stored replay document, as the store holds it. */
function replayColumn(f: ReturnType<typeof fixture>, sessionId: string) {
	const value = readSessionMetaCollection(
		f.db,
		sessionId,
		"trailing_blank_decisions",
	);
	if (typeof value !== "string")
		throw new Error("expected a saved replay document");
	return value;
}

// A known limit of a rule that stores nothing of its own: whether a kept call
// is sent with its arguments is decided again on every pass from the removal
// records. While they cannot be read, the call is sent with the marker again,
// on any pass, and once they can be read, with its arguments again. Each
// change rewrites the cached prompt from that call on.
describe("removal records that become unreadable and then readable again", () => {
	for (const omp of hosts)
		it(`send the marker while unreadable and the arguments again after, on passes without rebuild permission (${omp ? "Oh My Pi" : "Pi"})`, async () => {
			const raw = [
				userMessage("run", 1) as Message,
				...arc({ model: codex, withNative: true }),
				userMessage("next", 4) as Message,
			];
			const sessionId = `recorded-readability-${omp}`;
			const f = fixture(sessionId, raw, router, {}, omp);
			await f.pass();
			const tag = f.dropRemoved();
			const real = await f.pass();
			expect(f.permitted()).toBe(false);
			expect(argsOf(real)).toEqual(realArgs(false));

			const readable = replayColumn(f, sessionId);
			updateReplayDocument(f.db, sessionId, (doc) => {
				(doc.piNative as Record<string, unknown>).toolInputs = "malformed";
				return true;
			});
			const unreadable = await f.pass();
			expect(f.permitted()).toBe(false);
			expect(argsOf(unreadable)).toEqual(marker(tag));

			writeSessionMetaCollection(
				f.db,
				sessionId,
				"trailing_blank_decisions",
				readable,
			);
			const again = await f.pass();
			expect(f.permitted()).toBe(false);
			expect(JSON.stringify(again)).toBe(JSON.stringify(real));
		});
});

// The saved request is all a fallback has, and a request saved with the
// marker no longer holds the arguments the model wrote. So a fallback to it
// sends the marker again, byte for byte, even when the removal record is
// readable. Passes after a fallback keep replaying the saved request until a
// pass may rebuild the cached prefix (the existing saved-request replay), so
// the marker stays until then; that pass (here after `/ctx-flush`) renders
// from the host's history and sends the arguments.
describe("a fallback to a saved request that already holds the marker", () => {
	for (const omp of hosts)
		for (const custom of kinds)
			it(`sends that request again until a pass may rebuild, which sends the arguments (${label(omp, custom)})`, async () => {
				const raw = [
					userMessage("run", 1) as Message,
					...arc({ model: codex, withNative: true, custom }),
					userMessage("next", 4) as Message,
				];
				const sessionId = `recorded-saved-marker-${omp}-${custom}`;
				const f = fixture(sessionId, raw, router, {}, omp);
				await f.pass();
				// An older release served the `full` row with the marker, and saved
				// that request.
				const tag = f.setDropped(CALL, "full");
				const saved = await f.pass();
				expect(argsOf(saved)).toEqual(marker(tag));
				// The removal record that release also kept.
				saveNativeToolInputs(
					f.db,
					sessionId,
					new Map([[CALL, NATIVE_TOOL_REMOVAL_MARKER]]),
				);
				f.failNextAfterPipeline();
				const fallback = await f.pass();
				expect(f.logs.join("\n")).toContain("LKG replay served");
				expect(JSON.stringify(fallback)).toBe(JSON.stringify(saved));
				const replayed = await f.pass();
				expect(f.permitted()).toBe(false);
				expect(JSON.stringify(replayed)).toBe(JSON.stringify(saved));
				await f.flush();
				const next = await f.pass();
				expect(f.permitted()).toBe(true);
				expect(argsOf(next)).toEqual(realArgs(custom));
				expect(nativeInput(next, custom)).toBe(realNative(custom));
			});
});

// On a model whose thinking is signed over every byte before it, an older
// release's request carried this call with the marker, and the reply's
// thinking was signed over those bytes. On a route where the call now gets
// its real arguments (here Claude on Amazon Bedrock), the next request sends
// them in front of that thinking, so the provider rejects it once; the
// rejection arms the existing recovery for a rejected thinking signature, and
// the request after it leaves that thinking out. Neither Pi nor Oh My Pi
// resends this rejection by itself, so that is the person's next message.
// Anthropic's own API keeps the marker, so its next request is accepted.
const LIVE_BINDING_400 = `400 ${JSON.stringify({
	type: "error",
	error: {
		type: "invalid_request_error",
		message:
			"messages.3.content.0: Invalid `signature` in `thinking` block. The block is bound to a different conversation. Content before this block differs from when it was created, first at `messages.1.content.2`.",
	},
})}`;

/** A stand-in for a provider signature: a digest of the arguments it covers. */
const signatureOver = (args: unknown) =>
	`sig-${new Bun.CryptoHasher("sha256").update(JSON.stringify(args)).digest("hex")}`;

const opusOnBedrock: Model = {
	...opus,
	provider: "amazon-bedrock",
	api: "bedrock-converse-stream",
};
const signedRoutes = [
	{ route: "Amazon Bedrock", model: opusOnBedrock, keepsMarker: false },
	{ route: "Anthropic's own API", model: opus, keepsMarker: true },
];

describe("a session that served the marker on a model that signs its thinking over the prefix", () => {
	for (const { route, model, keepsMarker } of signedRoutes)
		for (const omp of hosts)
			for (const custom of kinds)
				it(`${keepsMarker ? "keeps the marker, and its next request is accepted" : "has its next request rejected once, and the message after it recovers"}, on ${route} (${label(omp, custom)})`, async () => {
					const sessionId = `recorded-signed-${model.provider}-${omp}-${custom}`;
					const opening = [
						userMessage("run", 1) as Message,
						...arc({ model: codex, withNative: true, custom, input: LARGE }),
						userMessage("next", 4) as Message,
					];
					const f = fixture(sessionId, opening, codex, {}, omp);
					await f.pass();
					const tag = f.dropRemoved();
					await f.pass();
					// The session moves to the prefix-bound model, where the older
					// release served this call with the marker.
					await f.pass(0, opening, model);
					const signature = signatureOver(marker(tag));
					const reply = assistantMessage("answered", 5, {
						api: model.api,
						provider: model.provider,
						model: model.id,
						content: [
							{
								type: "thinking",
								thinking: "reasoned",
								thinkingSignature: signature,
							},
							{ type: "text", text: "answered" },
						],
					}) as Message;
					const history = [
						...opening,
						reply,
						userMessage("question", 6) as Message,
					];
					// A provider accepts a signed block only after the bytes it covers.
					const accepted = (messages: Message[]) =>
						!JSON.stringify(messages).includes(signature) ||
						signatureOver(argsOf(messages)) === signature;

					const next = await f.pass(0, history, model);
					if (keepsMarker) {
						expect(argsOf(next)).toEqual(marker(tag));
						expect(accepted(next)).toBe(true);
						expect(JSON.stringify(await f.pass(0, history, model))).toBe(
							JSON.stringify(next),
						);
						return;
					}
					expect(argsOf(next)).toEqual(realArgs(custom, LARGE));
					expect(accepted(next)).toBe(false);
					expect(
						handlePiProviderFailure({
							db: f.db,
							sessionId,
							message: {
								role: "assistant",
								provider: model.provider,
								model: model.id,
								stopReason: "error",
								errorMessage: LIVE_BINDING_400,
							},
						}),
					).toEqual({ kind: "thinking_binding", armed: true });
					const retried = await f.pass(0, history, model);
					expect(argsOf(retried)).toEqual(realArgs(custom, LARGE));
					expect(accepted(retried)).toBe(true);
					expect(JSON.stringify(await f.pass(0, history, model))).toBe(
						JSON.stringify(retried),
					);
				});
});
