import { rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createTestTempDirFromPath } from "@magic-context/core/shared/test-temp-dir";
import { registerPiGuardedContext } from "../pi-context-refusal";
import { __setPiHarnessKindForTesting } from "../pi-harness-kind";
import { observePiComparison } from "./dispatch-comparison-probe";
import type { CustomHost } from "./omp-custom-host";
import {
	type FoldMessage,
	type FoldModel,
	stampFolds,
} from "./omp-fold-shapes";

/*
 * A turn that Oh My Pi continues from the response the provider stored. The
 * host's own code builds both requests and decides whether the second one can be
 * sent as a continuation; the plugin's registered hooks judge them.
 */

export const CHAIN_CWD = "/fixture/project";

// biome-ignore lint/suspicious/noExplicitAny: foreign wire shape
type Body = any;

/** Runs `create` as if the process was started from an Oh My Pi of `version`. */
function onHost<T>(version: string, create: () => T): T {
	const root = createTestTempDirFromPath(join(tmpdir(), "mc-omp-chain-"));
	const entry = join(root, "omp.js");
	writeFileSync(entry, "// Fixture for the running Oh My Pi entrypoint.");
	writeFileSync(
		join(root, "package.json"),
		JSON.stringify({ name: "@oh-my-pi/pi-coding-agent", version }),
	);
	const argv1 = process.argv[1];
	process.argv[1] = entry;
	try {
		return create();
	} finally {
		process.argv[1] = argv1;
		rmSync(root, { recursive: true, force: true });
	}
}

let sessions = 0;

/** The plugin's hooks on an Oh My Pi of `version`, with nothing behind them. */
export function chainGuard(version: string, model: FoldModel) {
	__setPiHarnessKindForTesting("omp");
	const session = `omp-chain-${++sessions}`;
	const handlers = new Map<string, (event: unknown, ctx: unknown) => unknown>();
	const refusals: string[] = [];
	let prepared: readonly FoldMessage[] = [];
	const ctx = {
		cwd: CHAIN_CWD,
		hasUI: true,
		signal: new AbortController().signal,
		ui: { notify: () => undefined },
		sessionManager: { getSessionId: () => session, getBranch: () => [] },
		getContextUsage: () => ({ tokens: 0, percent: 0, contextWindow: 100_000 }),
		model,
		abort: () => undefined,
	};
	onHost(version, () =>
		registerPiGuardedContext(
			{
				on: (name: string, fn: (event: unknown, ctx: unknown) => unknown) =>
					handlers.set(name, fn),
				appendEntry: (_: string, data: { message: string }) =>
					refusals.push(data.message),
			} as never,
			async () => ({ messages: structuredClone(prepared) }) as never,
		),
	);
	const emit = (name: string, event: unknown = {}) =>
		handlers.get(name)?.(event, ctx);
	emit("agent_start");
	return {
		async pass(messages: readonly FoldMessage[]) {
			prepared = messages;
			await emit("context", {
				messages: [{ role: "user", content: "input", timestamp: 99 }],
			});
		},
		/** What the hook returns for the request, and why it is refused. */
		send(body: Body): {
			refusal?: string;
			difference?: string;
			frame: unknown;
		} {
			const before = refusals.length;
			const { result: frame, difference } = observePiComparison(() =>
				emit("before_provider_request", {
					payload: structuredClone(body),
				}),
			);
			return {
				frame,
				difference: difference?.detail,
				...(refusals.length > before ? { refusal: refusals.at(-1) } : {}),
			};
		},
		respond(message: unknown) {
			emit("assistant_message", { message: structuredClone(message) });
		},
	};
}

/** What the model answered: a call when a result follows, else a text. */
export function chainReply(model: FoldModel, calls: number): FoldMessage {
	const items = calls
		? Array.from({ length: calls }, (_, index) => ({
				type: "function_call",
				id: `fc_call_${index + 1}`,
				call_id: `call_${index + 1}`,
				name: "read",
				arguments: "{}",
			}))
		: [
				{
					type: "message",
					role: "assistant",
					id: "msg_1",
					status: "completed",
					content: [{ type: "output_text", text: "done", annotations: [] }],
				},
			];
	return {
		role: "assistant",
		api: model.api,
		provider: model.provider,
		model: model.id,
		stopReason: calls ? "toolUse" : "stop",
		responseId: "resp_1",
		usage: {},
		content: calls
			? items.map((item) => ({
					type: "toolCall",
					id: `${(item as { call_id: string }).call_id}|${item.id}`,
					name: "read",
					arguments: {},
				}))
			: [
					{
						type: "text",
						text: "done",
						textSignature: JSON.stringify({ v: 1, id: "msg_1" }),
					},
				],
		providerPayload: {
			type: "openaiResponsesHistory",
			provider: model.provider,
			dt: true,
			items,
		},
	};
}

export interface ChainTurn {
	/** What the plugin prepared behind the response the host continues. */
	prepared: readonly FoldMessage[];
	/** What the host converts instead; the prepared messages when left out. */
	sent?: readonly FoldMessage[];
	/** Calls of the continued response; it is a text answer without one. */
	calls?: number;
	/** The date of the first and of the second request. */
	dates?: readonly [string, string];
	/** The folder of the second request, when the session has moved. */
	cwd?: string;
	/** Changes the items the host built. */
	change?: (input: Body[]) => Body[];
}

/** The second request of a turn as the host builds it, and the plugin's verdict. */
export async function chainTurn(
	host: CustomHost,
	model: FoldModel,
	turn: ChainTurn,
): Promise<{
	continued: boolean;
	input: Body[];
	refusal?: string;
	difference?: string;
	/** What the hook returned instead of letting the request go out as it is. */
	frame: unknown;
}> {
	const [first, second] = turn.dates ?? ["2026-01-01", "2026-01-01"];
	const reply = chainReply(model, turn.calls ?? 0);
	const start: FoldMessage[] = [
		{
			role: "user",
			content: [
				{ type: "text", text: "<session-history>managed</session-history>" },
			],
		},
		{ role: "user", content: [{ type: "text", text: "prompt" }] },
	];
	const history = (tail: readonly FoldMessage[]) =>
		stampFolds([...start, reply, ...tail]);
	const injector = host.reminders();
	const request = (messages: FoldMessage[], date: string, cwd = CHAIN_CWD) =>
		host.encode(
			injector.transform(
				{ systemPrompt: ["system"], messages: host.convert(messages, model) },
				date,
				cwd,
			).messages,
			model,
		);
	const opening = stampFolds(start);
	const guard = chainGuard(host.version, model);
	await guard.pass(opening);
	const before = await request(opening, first);
	const refusedFirst = guard.send(before).refusal;
	if (refusedFirst) throw new Error(`the first request: ${refusedFirst}`);
	const stamped = history([])[2];
	guard.respond(stamped);
	await guard.pass(history(turn.prepared));
	const full = await request(
		history(turn.sent ?? turn.prepared),
		second,
		turn.cwd,
	);
	const items = (reply.providerPayload as { items: unknown[] }).items;
	const delta = host.delta(before, items, full);
	const input = (turn.change ?? ((value) => value))(delta ?? full.input);
	const verdict = guard.send({
		...full,
		input,
		...(delta ? { previous_response_id: "resp_1" } : {}),
	});
	return { continued: !!delta, input, ...verdict };
}
