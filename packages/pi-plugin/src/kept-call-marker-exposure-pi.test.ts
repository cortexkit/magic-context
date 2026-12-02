// Which dropped tool calls a Pi or Oh My Pi request still carries with the
// `{"dropped": …}` marker in place of the arguments the model wrote, on a
// session that stays on one model that keeps tool pairs beside its reasoning
// (Azure OpenAI Responses, Pi's router). Each scenario drives the context
// handler pass by pass and counts, per returned request, the tool calls whose
// arguments are not the model's own. A string-input (grammar) tool such as
// codemode makes Pi refuse such a request before sending it.
import { afterEach, describe, expect, it } from "bun:test";
import {
	getTagsBySession,
	queuePendingOp,
	updateSessionMeta,
	updateTagStatus,
} from "@magic-context/core/features/magic-context/storage";
import {
	arc,
	argsOf,
	fixture,
	type Message,
	type Model,
	nativeItem,
	opus,
	router,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import { NATIVE_TOOL_REMOVAL_MARKER } from "./native-replay-pi";
import { userMessage } from "./test-utils.test";

afterEach(runCleanups);

const azure: Model = {
	id: "gpt-5-azure",
	provider: "azure-openai-responses",
	api: "azure-openai-responses",
	contextWindow: 100_000,
	maxTokens: 4096,
};

const gateway: Model = { ...opus, provider: "claude-gateway" };
const anthropicAlias: Model = { ...azure, provider: "anthropic" };

const CALLS = 30;
const id = (n: number) => `call-${n}|fc-${n}`;
// Inputs of mixed size: some under the skeleton size limit, some over it.
const input = (n: number) =>
	`const v${n} = await run(${n});\n`.repeat(n % 3 === 0 ? 120 : 4 + (n % 5));

function history(
	model: Model,
	options: {
		custom: boolean;
		thinking?: boolean;
		withNative?: boolean;
		skip?: number;
		outputRepeat?: number;
		unsigned?: boolean;
	},
): Message[] {
	const messages: Message[] = [userMessage("start", 1) as Message];
	for (let n = 0; n < CALLS; n++) {
		if (options.skip === n) continue;
		messages.push(
			...arc({
				model,
				custom: options.custom,
				thinking: options.thinking ?? true,
				withNative: options.withNative ?? false,
				id: id(n),
				time: 2 + n * 2,
				input: input(n),
				output: `output ${n} `.repeat(options.outputRepeat ?? 400),
			}),
		);
	}
	messages.push(userMessage("continue", 1000) as Message);
	if (options.unsigned)
		for (const message of messages) {
			delete message.usage;
			for (const part of Array.isArray(message.content)
				? (message.content as Message[])
				: [])
				if (part.type === "thinking") delete part.thinkingSignature;
		}
	return messages;
}

interface Count {
	pass: string;
	marker: number;
	other: number;
	nativeMarker: number;
	permitted: boolean | undefined;
}

/** Tool calls whose arguments are not the model's own. */
function count(
	label: string,
	messages: Message[],
	custom: boolean,
	permitted: boolean | undefined,
): Count {
	const key = custom ? "input" : "code";
	let marker = 0;
	let other = 0;
	let nativeMarker = 0;
	for (const message of messages) {
		for (const part of Array.isArray(message.content)
			? (message.content as Message[])
			: []) {
			if (part?.type !== "toolCall") continue;
			const args = part.arguments as Record<string, unknown>;
			if (typeof args?.dropped === "string") marker++;
			else if (typeof args?.[key] !== "string") other++;
		}
		const payload = message.providerPayload as
			| { items?: Message[] }
			| undefined;
		for (const item of Array.isArray(payload?.items) ? payload.items : []) {
			if (
				(item?.type === "function_call" &&
					(item.arguments === NATIVE_TOOL_REMOVAL_MARKER ||
						String(item.arguments).includes('"dropped"'))) ||
				(item?.type === "custom_tool_call" && item.input === "")
			)
				nativeMarker++;
		}
	}
	return { pass: label, marker, other, nativeMarker, permitted };
}

const hosts = [false, true] as const;
const kinds = [true, false] as const;
const label = (omp: boolean, custom: boolean) =>
	`${omp ? "Oh My Pi" : "Pi"}, ${custom ? "custom" : "function"} call`;

function session(
	name: string,
	omp: boolean,
	custom: boolean,
	model: Model,
	options: Parameters<typeof history>[1] = { custom },
	fixtureOptions: Record<string, unknown> = {},
) {
	const messages = history(model, { ...options, custom });
	const f = fixture(name, messages, model, fixtureOptions, omp);
	const counts: Count[] = [];
	const run = async (
		pass: string,
		percent = 0,
		input: Message[] = messages,
	) => {
		const out = await f.pass(percent, input);
		counts.push(count(pass, out, custom, f.permitted()));
		return out;
	};
	const toolTags = () =>
		getTagsBySession(f.db, name)
			.filter((tag) => tag.type === "tool")
			.sort((a, b) => a.tagNumber - b.tagNumber);
	const queue = (n: number) => {
		for (const tag of toolTags().slice(0, n))
			queuePendingOp(f.db, name, tag.tagNumber, "drop");
	};
	const modes = () =>
		toolTags()
			.filter((tag) => tag.status === "dropped")
			.map((tag) => tag.dropMode ?? "null")
			.reduce<Record<string, number>>((all, mode) => {
				all[mode] = (all[mode] ?? 0) + 1;
				return all;
			}, {});
	const report = (scenario: string) =>
		console.log(
			`EXPOSURE ${JSON.stringify({ scenario, host: label(omp, custom), counts, modes: modes(), records: f.records().length })}`,
		);
	return { f, run, queue, modes, counts, report, messages, toolTags };
}

// Options under which the fixture's force-band passes select emergency drops.
const EMERGENCY_OPTIONS = { protectedTags: 2, heuristics: {} };

const markers = (counts: Count[]) => counts.map((c) => c.marker);

describe("a session that stays on a model that keeps tool pairs", () => {
	for (const omp of hosts)
		for (const custom of kinds) {
			it(`keeps the model's arguments for ctx_reduce drops applied on a rebuild (${label(omp, custom)})`, async () => {
				const s = session(`ordinary-${omp}-${custom}`, omp, custom, azure);
				await s.run("first");
				s.queue(12);
				await s.run("defer");
				await s.run("execute", 90);
				await s.run("defer after");
				await s.run("defer again");
				s.report("ctx_reduce queue, execute");
				expect(markers(s.counts)).toEqual([0, 0, 0, 0, 0]);
				expect(s.counts.every((c) => c.other === 0)).toBe(true);
			});

			it(`keeps the model's arguments for emergency drops in the force band (${label(omp, custom)})`, async () => {
				const s = session(
					`emergency-${omp}-${custom}`,
					omp,
					custom,
					azure,
					{
						custom,
						outputRepeat: 700,
					},
					EMERGENCY_OPTIONS,
				);
				await s.run("first");
				await s.run("force 90", 90);
				await s.run("force 96", 96);
				await s.run("defer after");
				s.report("emergency");
				expect(Object.keys(s.modes())).toEqual(["skeleton_real"]);
				expect(markers(s.counts)).toEqual([0, 0, 0, 0]);
			});

			it(`keeps the model's arguments in a subagent's emergency drops (${label(omp, custom)})`, async () => {
				const s = session(
					`subagent-${omp}-${custom}`,
					omp,
					custom,
					azure,
					{
						custom,
						outputRepeat: 700,
					},
					EMERGENCY_OPTIONS,
				);
				updateSessionMeta(s.f.db, `subagent-${omp}-${custom}`, {
					isSubagent: true,
				});
				await s.run("first");
				await s.run("force 96", 96);
				await s.run("execute", 90);
				await s.run("defer after");
				s.report("subagent");
				expect(Object.keys(s.modes())).toEqual(["skeleton_real"]);
				expect(markers(s.counts)).toEqual([0, 0, 0, 0]);
			});

			for (const [route, model] of Object.entries({
				azure,
				router,
				gateway,
				anthropicAlias,
			})) {
				it(`stores real arguments for /ctx-flush on ${route} (${label(omp, custom)})`, async () => {
					const s = session(
						`flush-${route}-${omp}-${custom}`,
						omp,
						custom,
						model,
						{ custom, withNative: true },
					);
					await s.run("first");
					s.queue(12);
					await s.f.flush();
					const flushed = await s.run("after flush");
					expect(s.f.permitted()).toBe(true);
					expect(s.modes()).toEqual({ skeleton_real: 12 });
					expect(s.f.records()).toEqual([]);
					const deferred = await s.run("defer");
					expect(JSON.stringify(deferred)).toBe(JSON.stringify(flushed));
					s.f.restart();
					const restarted = await s.run("after restart");
					for (const out of [flushed, deferred, restarted]) {
						for (const n of [0, 5, 11]) {
							const args = custom ? { input: input(n) } : { code: input(n) };
							expect(argsOf(out, id(n))).toEqual(args);
							expect(
								nativeItem(out, id(n))?.[custom ? "input" : "arguments"],
							).toBe(custom ? input(n) : JSON.stringify(args));
						}
					}
					expect(markers(s.counts)).toEqual([0, 0, 0, 0]);
					expect(s.counts.map((c) => c.nativeMarker)).toEqual([0, 0, 0, 0]);
				});
			}

			it(`forgets an undecided /ctx-flush when the session is released (${label(omp, custom)})`, async () => {
				const s = session(`flush-restart-${omp}-${custom}`, omp, custom, azure);
				await s.run("first");
				s.queue(12);
				await s.f.flush();
				s.f.restart();
				await s.run("after restart");
				await s.run("after rebuild", 90);
				expect(s.modes()).toEqual({ full: 12 });
				s.f.forceFold();
				await s.run("after fold");
				expect(markers(s.counts)).toEqual([0, 12, 12, 0]);
			});

			it(`removes the calls /ctx-flush drops when they carry no reasoning (${label(omp, custom)})`, async () => {
				const s = session(`flush-plain-${omp}-${custom}`, omp, custom, azure, {
					custom,
					thinking: false,
				});
				await s.run("first");
				s.queue(12);
				await s.f.flush();
				await s.run("after flush");
				await s.run("defer");
				s.report("/ctx-flush, calls without reasoning");
				expect(markers(s.counts)).toEqual([0, 0, 0]);
			});

			it(`sends the marker for a ctx_reduce drop applied while its call was absent, once the call is back (${label(omp, custom)})`, async () => {
				const s = session(`absent-${omp}-${custom}`, omp, custom, azure);
				await s.run("first");
				s.queue(1);
				// The queued call is left out of this pass's messages, so the drop
				// is stored as `full` without a plan.
				await s.run(
					"execute without the call",
					90,
					history(azure, { custom, skip: 0 }),
				);
				await s.run("call back, defer");
				await s.run("call back, execute", 90);
				s.f.forceFold();
				await s.run("HARD fold");
				s.report("ctx_reduce drop applied while its call was absent");
				expect(markers(s.counts)).toEqual([0, 0, 1, 1, 0]);
			});
		}

	it("a fresh /ctx-flush never converts a row that was already sending the marker", async () => {
		const s = session("flush-beside-old-marker", false, true, router);
		await s.run("first");
		const olderTag = s.f.setDropped(id(0), "full");
		const before = await s.run("marker already served");
		const earlierArgs = argsOf(before, id(0));
		expect(earlierArgs).toEqual({ dropped: `[dropped §${olderTag}§]` });
		// Even a stale queue entry for the same row must not enroll it again.
		s.queue(2);
		await s.f.flush();
		for (const out of [await s.run("after flush"), await s.run("defer")]) {
			expect(argsOf(out, id(0))).toEqual(earlierArgs);
			expect(argsOf(out, id(1))).toEqual({ input: input(1) });
		}
		expect(s.f.tag(id(0)).dropMode).toBe("full");
		expect(s.f.tag(id(1)).dropMode).toBe("skeleton_real");
	});

	it("forgets a flushed row that was restored before its call could be decided", async () => {
		const sessionId = "flush-restored";
		const s = session(sessionId, false, true, azure);
		await s.run("first");
		s.queue(1);
		await s.f.flush();
		updateTagStatus(s.f.db, sessionId, s.f.tag(id(0)).tagNumber, "active");
		await s.run("restored");
		const tag = s.f.setDropped(id(0), "full");
		const out = await s.run("separately dropped", 90);
		expect(argsOf(out, id(0))).toEqual({ dropped: `[dropped §${tag}§]` });
		expect(s.f.tag(id(0)).dropMode).toBe("full");
	});

	it("does not decide a flushed tool call until its result is present", async () => {
		const s = session("flush-incomplete", false, true, azure);
		await s.run("first");
		s.queue(1);
		await s.f.flush();
		const withoutResult = s.messages.filter((m) => m.toolCallId !== id(0));
		const incomplete = await s.run("incomplete flush", 10, withoutResult);
		expect(s.f.permitted()).toBe(true);
		expect(argsOf(incomplete, id(0))).toEqual({ input: input(0) });
		expect(s.f.tag(id(0)).dropMode).toBe("full");
		expect(argsOf(await s.run("complete pair, defer"), id(0))).toEqual({
			input: input(0),
		});
		expect(s.f.tag(id(0)).dropMode).toBe("full");
		await s.run("complete pair, rebuild", 90);
		expect(s.f.tag(id(0)).dropMode).toBe("skeleton_real");
	});

	it("does not enroll a command that ran on Anthropic's own API", async () => {
		const s = session("flush-command-anthropic", false, true, azure);
		await s.run("first");
		s.queue(1);
		// A later context pass may see a different selected model than the command.
		await s.f.flush(opus);
		const out = await s.run("non-Anthropic pass");
		const tag = s.f.tag(id(0));
		expect(argsOf(out, id(0))).toEqual({
			dropped: `[dropped §${tag.tagNumber}§]`,
		});
		expect(tag.dropMode).toBe("full");
	});

	for (const omp of hosts)
		it(`sends the marker on OpenAI Codex for a ctx_reduce drop applied while its call was absent, on passes that may not rebuild (${label(omp, true)})`, async () => {
			const codex: Model = {
				...azure,
				id: "sol",
				provider: "openai-codex",
				api: "openai-codex-responses",
			};
			const s = session(`absent-codex-${omp}`, omp, true, codex);
			await s.run("first");
			s.queue(1);
			await s.run(
				"execute without the call",
				90,
				history(codex, { custom: true, skip: 0 }),
			);
			await s.run("call back, defer");
			await s.run("call back, defer again");
			await s.run("call back, execute", 90);
			await s.run("defer after");
			s.report("ctx_reduce drop applied while its call was absent, on Codex");
			expect(markers(s.counts)).toEqual([0, 0, 1, 1, 0, 0]);
		});
});
