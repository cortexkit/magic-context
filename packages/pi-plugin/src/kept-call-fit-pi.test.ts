import { afterEach, describe, expect, it, spyOn } from "bun:test";
import { saveNativeToolInputs } from "@magic-context/core/features/magic-context/storage-native-replay";
import * as logger from "@magic-context/core/shared/logger";
import {
	arc,
	argsOf,
	CALL,
	codex,
	fixture,
	type Message,
	type Model,
	marker,
	router,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import { setPiTransformTimingObserver } from "./context-perf-hooks";
import { NATIVE_TOOL_REMOVAL_MARKER } from "./native-replay-pi";
import {
	classifyPiOutgoingFit,
	estimatePiOutgoingInputTokens,
} from "./pi-raw-fallback";
import { userMessage } from "./test-utils.test";

afterEach(runCleanups);

// A dropped call kept in place is sent with the arguments the model wrote
// once a removal of its pair is recorded. A session an older release served
// with a short `{"dropped": …}` marker in their place therefore sends a larger
// request on its next pass, in its older part, whether or not that pass may
// rebuild. The outgoing fit check must run on such a pass; once the request
// stops growing, it is skipped again as before.

const hosts = [false, true] as const;
const host = (omp: boolean) => (omp ? "Oh My Pi" : "Pi");

/** Collects the fit selection ("estimate" or "skip") of each pass. */
function fitSelections() {
	const seen: string[] = [];
	const restore = setPiTransformTimingObserver(({ stage, extra }) => {
		if (stage === "fitAdmissionSelection") seen.push(String(extra));
	});
	return {
		/** The selections since the last call. */
		take: () => seen.splice(0),
		restore,
	};
}

/** The request with the given arguments in place of the call's. */
function withArguments(messages: Message[], args: unknown): Message[] {
	return messages.map((message) =>
		Array.isArray(message.content)
			? {
					...message,
					content: (message.content as Message[]).map((part) =>
						part.type === "toolCall" && part.id === CALL
							? { ...part, arguments: args }
							: part,
					),
				}
			: message,
	);
}

describe("a kept dropped call that now carries its real arguments", () => {
	for (const omp of hosts) {
		it(`is fit-checked on the first pass that sends them, and a request over the window is not returned unchecked (${host(omp)})`, async () => {
			// A 20,000-token window (the smallest the handler trusts). The marker
			// request fits it; with the call's 90 KB of arguments it is over the
			// window by its bytes alone. The host reports usage the marker
			// request left, far below the window.
			const small: Model = {
				...router,
				contextWindow: 20_000,
				maxTokens: 1_000,
			};
			const raw = [
				userMessage("run", 1) as Message,
				...arc({
					model: codex,
					input: "const a = 1;\n".repeat(6_500),
					output: "o".repeat(500),
				}),
				userMessage("t".repeat(2_500), 4) as Message,
			];
			const sessionId = `kept-fit-over-${omp}`;
			const f = fixture(sessionId, raw, small, {}, omp);
			const fit = fitSelections();
			try {
				// Tags the call on a request that fits: in the session this stands
				// for, the call was removed on a model that allowed it before the
				// session moved here.
				await f.pass(
					10,
					raw.map((message) =>
						message.role === "assistant"
							? withArguments([message], { code: "const a = 1;" })[0]
							: message,
					),
				);
				// As an older release leaves it: a `full` row served with the
				// marker on this model.
				const tag = f.setDropped(CALL, "full");
				const served = await f.pass(10);
				expect(argsOf(served)).toEqual(marker(tag));
				// The construction: the marker request fits the window, and the
				// same request with the call's real arguments is over it by its
				// bytes alone.
				const fitOf = (messages: Message[]) =>
					classifyPiOutgoingFit(
						estimatePiOutgoingInputTokens(
							messages,
							{
								modelKey: `${small.provider}/${small.id}`,
								systemTokens: 1,
								toolDefinitionTokens: 0,
							},
							undefined,
							small.contextWindow,
						),
						small.contextWindow,
					);
				expect(fitOf(served)).not.toBe("over-window-proof");
				expect(fitOf(withArguments(served, argsOf(raw)))).toBe(
					"over-window-proof",
				);
				await f.pass(10);
				fit.take();
				// The removal record that release also kept.
				saveNativeToolInputs(
					f.db,
					sessionId,
					new Map([[CALL, NATIVE_TOOL_REMOVAL_MARKER]]),
				);
				const before = f.results.length;
				let returned: Message[] | undefined;
				let refusal: unknown;
				let lines: string[] = [];
				const log = spyOn(logger, "sessionLog");
				try {
					returned = await f.pass(10);
				} catch (error) {
					refusal = error;
				} finally {
					lines = log.mock.calls
						.filter(([id]) => id === sessionId)
						.map(([, line]) => String(line));
					log.mockRestore();
				}
				// The pass has no rebuild permission and no pressure, and still runs
				// the fit check.
				expect(f.results[before]?.prefixBustPermitted).toBe(false);
				expect(fit.take()[0]).toBe("estimate");
				if (omp) {
					// Oh My Pi's fit check refuses only protected tool results that
					// cannot fit by themselves; any other request over the window goes
					// to the provider, whose overflow error starts the existing
					// recovery, as for any other Oh My Pi request that outgrows it.
					expect(returned).toBeDefined();
					return;
				}
				// On Pi the check proves the request over the window and starts the
				// existing reclaim. The call stays (this model keeps it), so the pass
				// falls back to the saved request, which fits, or is refused.
				expect(
					lines.some((line) =>
						line.startsWith("outgoing fit: over-window-proof"),
					),
				).toBe(true);
				if (returned) expect(fitOf(returned)).not.toBe("over-window-proof");
				else expect(String(refusal)).toContain("window");
			} finally {
				fit.restore();
			}
		});

		it(`is fit-checked once when they fit, and not again while the request does not grow (${host(omp)})`, async () => {
			const raw = [
				userMessage("run", 1) as Message,
				...arc({ model: codex, input: "const a = 1;\n".repeat(200) }),
				userMessage("next", 4) as Message,
			];
			const f = fixture(`kept-fit-fits-${omp}`, raw, router, {}, omp);
			const fit = fitSelections();
			try {
				await f.pass(10);
				fit.take();
				f.dropRemoved();
				const first = await f.pass(10);
				expect(argsOf(first)).toEqual({ code: "const a = 1;\n".repeat(200) });
				expect(fit.take()).toEqual(["estimate"]);
				const next = await f.pass(10);
				expect(fit.take()).toEqual(["skip"]);
				expect(JSON.stringify(next)).toBe(JSON.stringify(first));
				// A restart forgets the last request; the first one after it is
				// checked once more, with the same bytes.
				f.restart();
				const restarted = await f.pass(10);
				expect(f.permitted()).toBe(false);
				expect(fit.take()).toEqual(["estimate"]);
				expect(JSON.stringify(restarted)).toBe(JSON.stringify(first));
				await f.pass(10);
				expect(fit.take()).toEqual(["skip"]);
			} finally {
				fit.restore();
			}
		});
	}
});

describe("a session without a dropped call kept with its real arguments", () => {
	const raw = [
		userMessage("run", 1) as Message,
		...arc({ model: codex, input: "const a = 1;\n".repeat(200) }),
		...arc({
			model: codex,
			id: "call-b|fc-b",
			time: 4,
			input: "const b = 2;\n".repeat(200),
		}),
		userMessage("next", 6) as Message,
	];
	/** Steady passes, then a restart and two more: none checks the fit. */
	const steady = async (
		session: ReturnType<typeof fixture>,
		fit: ReturnType<typeof fitSelections>,
	) => {
		await session.pass(10);
		fit.take();
		// Restarting forgets the request this process returned last.
		session.restart();
		await session.pass(10);
		await session.pass(10);
		expect(fit.take()).toEqual(["skip", "skip"]);
	};
	for (const omp of hosts) {
		it(`never has its fit checked for that reason (${host(omp)})`, async () => {
			const f = fixture(`kept-fit-none-${omp}`, raw, router, {}, omp);
			const fit = fitSelections();
			try {
				await f.pass(10);
				await steady(f, fit);
				// A `full` drop without a removal record keeps its marker.
				const tag = f.setDropped(CALL, "full");
				expect(argsOf(await f.pass(10))).toEqual(marker(tag));
				await steady(f, fit);
				// A drop kept as a skeleton had its real arguments before.
				f.setDropped("call-b|fc-b", "skeleton_real");
				await steady(f, fit);
			} finally {
				fit.restore();
			}
		});
		it(`never has its fit checked for that reason when its drops are removed (${host(omp)})`, async () => {
			const f = fixture(`kept-fit-removed-${omp}`, raw, codex, {}, omp);
			const fit = fitSelections();
			try {
				await f.pass(10);
				f.dropRemoved();
				expect(argsOf(await f.pass(10))).toBeUndefined();
				await steady(f, fit);
			} finally {
				fit.restore();
			}
		});
	}
});
