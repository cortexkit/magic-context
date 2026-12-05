// Test support: build an Oh My Pi assistant message the way the host does.
// Responses stream events (the order the e2e mock provider sends, with the
// reasoning summary streamed as `full`, `deltas`, `textdone` or only inside
// the done item) go through the host's real `processResponsesStream`
// (pi-ai openai-shared.ts) into an event stream wrapped by the host's real
// healer (`wrapLeakedThinkingStream`). The stored items are what
// `onOutputItemDone` hands over, as the provider stores them. Callers load
// the host modules after pointing HOME and the XDG folders at a throwaway
// directory.

export type SummaryMode = "full" | "deltas" | "textdone" | "done";

/** How a gateway closes the reasoning item: matched, or with the id or index missing. */
export type ReasoningDone = "matched" | "noid-added" | "newid";

export type OmpHost = {
	name: string;
	process: (...args: any[]) => Promise<void>;
	wrap: (inner: unknown) => any;
	Stream: new () => any;
	encode: (options: unknown) => any[];
};

/** Load one pinned pi-ai copy from its package root (ending in a slash). */
export async function loadOmpHost(
	name: string,
	root: string,
): Promise<OmpHost> {
	const shared = await import(`${root}src/providers/openai-shared.ts`);
	const { wrapLeakedThinkingStream } = await import(
		`${root}src/utils/leaked-thinking-stream.ts`
	);
	const { AssistantMessageEventStream } = await import(
		`${root}src/utils/event-stream.ts`
	);
	return {
		name,
		process: shared.processResponsesStream,
		wrap: wrapLeakedThinkingStream,
		Stream: AssistantMessageEventStream,
		encode: shared.buildResponsesInput,
	};
}

export const MODEL_A = {
	api: "openai-responses",
	provider: "mock",
	id: "gpt-fixture-a",
	name: "gpt-fixture-a",
	baseUrl: "http://127.0.0.1:9/v1",
	input: ["text"],
	reasoning: true,
	identity: { class: "gpt" },
	compat: {},
	cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
	contextWindow: 200000,
	maxTokens: 8192,
};

/** One output item as the provider's done event carries it. */
export type OutputItem = Record<string, any>;

export function messageItem(id: string, text: string): OutputItem {
	return {
		type: "message",
		role: "assistant",
		id,
		status: "completed",
		content: [{ type: "output_text", text, annotations: [] }],
	};
}

export function reasoningItem(
	id: string,
	parts: readonly string[],
	extra: Record<string, unknown> = {},
): OutputItem {
	return {
		type: "reasoning",
		id,
		summary: parts.map((text) => ({ type: "summary_text", text })),
		...extra,
	};
}

export function callItem(n: number): OutputItem {
	return {
		type: "function_call",
		id: `fc_probe_${n}`,
		call_id: `call_probe_${n}`,
		name: "read",
		arguments: `{"path":"fixture-${n}.txt"}`,
		status: "completed",
	};
}

/** The Responses events a gateway sends for `output`, summary streamed as `mode`. */
export function streamEvents(
	output: readonly OutputItem[],
	mode: SummaryMode,
	options: { textCuts?: number; reasoningDone?: ReasoningDone } = {},
): Record<string, any>[] {
	const done = options.reasoningDone ?? "matched";
	const events: Record<string, any>[] = [];
	let seq = 0;
	const send = (event: Record<string, any>) =>
		events.push({ ...event, sequence_number: seq++ });
	const response = {
		id: "resp_probe",
		object: "response",
		created_at: 1,
		model: MODEL_A.id,
		status: "in_progress",
		output: [],
		usage: null,
	};
	send({ type: "response.created", response });
	output.forEach((item, outputIndex) => {
		const streamed = item.type === "reasoning" && mode !== "done";
		send({
			type: "response.output_item.added",
			output_index: outputIndex,
			item: {
				...structuredClone(item),
				...(item.type === "function_call" ? { arguments: "" } : {}),
				...(streamed ? { summary: [] } : {}),
				...(item.type === "reasoning" && done === "noid-added"
					? { id: undefined }
					: {}),
				status: "in_progress",
			},
		});
		if (item.type === "message") {
			item.content.forEach((part: any, contentIndex: number) => {
				const base = {
					item_id: item.id,
					output_index: outputIndex,
					content_index: contentIndex,
				};
				send({
					type: "response.content_part.added",
					...base,
					part: { ...part, text: "" },
				});
				const text: string = part.text;
				const pieces = Math.max(1, options.textCuts ?? 1);
				const step = Math.max(1, Math.ceil(text.length / pieces));
				for (let at = 0; at < text.length; at += step)
					send({
						type: "response.output_text.delta",
						...base,
						delta: text.slice(at, at + step),
						logprobs: [],
					});
				send({
					type: "response.output_text.done",
					...base,
					text,
					logprobs: [],
				});
				send({ type: "response.content_part.done", ...base, part });
			});
		} else if (streamed) {
			(item.summary as { text: string }[]).forEach((part, summaryIndex) => {
				const base = {
					item_id: item.id,
					output_index: outputIndex,
					summary_index: summaryIndex,
				};
				if (mode === "full")
					send({
						type: "response.reasoning_summary_part.added",
						...base,
						part: { type: "summary_text", text: "" },
					});
				if (mode === "full" || mode === "deltas") {
					const step = Math.max(1, Math.ceil(part.text.length / 3));
					for (let at = 0; at < part.text.length; at += step)
						send({
							type: "response.reasoning_summary_text.delta",
							...base,
							delta: part.text.slice(at, at + step),
						});
				}
				if (mode === "full" || mode === "textdone")
					send({
						type: "response.reasoning_summary_text.done",
						...base,
						text: part.text,
					});
				if (mode === "full")
					send({
						type: "response.reasoning_summary_part.done",
						...base,
						part: { type: "summary_text", text: part.text },
					});
			});
		} else if (item.type === "function_call") {
			send({
				type: "response.function_call_arguments.delta",
				item_id: item.id,
				output_index: outputIndex,
				delta: item.arguments,
			});
			send({
				type: "response.function_call_arguments.done",
				item_id: item.id,
				output_index: outputIndex,
				arguments: item.arguments,
			});
		}
		const unmatched = item.type === "reasoning" && done !== "matched";
		send({
			type: "response.output_item.done",
			...(unmatched ? {} : { output_index: outputIndex }),
			item:
				item.type === "reasoning" && done === "newid"
					? { ...structuredClone(item), id: `${item.id}_done` }
					: structuredClone(item),
		});
	});
	send({
		type: "response.completed",
		response: {
			...response,
			status: "completed",
			output: structuredClone(output),
			usage: {
				input_tokens: 10,
				output_tokens: 10,
				total_tokens: 20,
				input_tokens_details: { cached_tokens: 0 },
				output_tokens_details: { reasoning_tokens: 0 },
			},
		},
	});
	return events;
}

/**
 * Run one reply through the host: returns the live assistant message (blocks
 * as the context event sees them in the running process) with the stored
 * items in `providerPayload`, the way the provider stores them.
 */
export async function hostReply(
	host: OmpHost,
	output: readonly OutputItem[],
	mode: SummaryMode,
	options: { textCuts?: number; reasoningDone?: ReasoningDone } = {},
): Promise<any> {
	const inner = new host.Stream();
	const healed = host.wrap(inner);
	// What `createInitialResponsesAssistantMessage` returns (18.19.0).
	const message: any = {
		role: "assistant",
		content: [],
		api: MODEL_A.api,
		provider: MODEL_A.provider,
		model: MODEL_A.id,
		usage: {
			input: 0,
			output: 0,
			cacheRead: 0,
			cacheWrite: 0,
			totalTokens: 0,
			cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
		},
		stopReason: "stop",
		timestamp: 2,
	};
	const stored: OutputItem[] = [];
	inner.push({ type: "start", partial: message });
	const events = streamEvents(output, mode, options);
	await host.process(
		(async function* () {
			for (const event of events) yield structuredClone(event);
		})(),
		message,
		inner,
		MODEL_A,
		{ onOutputItemDone: (item: OutputItem) => stored.push(item) },
	);
	if (message.content.some((block: any) => block.type === "toolCall"))
		message.stopReason = "toolUse";
	inner.push({ type: "done", reason: message.stopReason, message });
	const result = await healed.result();
	return {
		...result,
		providerPayload: {
			type: "openaiResponsesHistory",
			provider: MODEL_A.provider,
			dt: true,
			items: stored,
		},
	};
}

/**
 * The session file's form of the message: Oh My Pi drops a thinking block's
 * signature when its reasoning item is already in the stored items, matched on
 * `encrypted_content` when non-empty, otherwise on `id`
 * (`stripReplayedReasoningSignatures`, pi-coding-agent session-persistence.ts).
 */
export function diskForm(message: any): any {
	const copy = structuredClone(message);
	const encrypted = new Set<string>();
	const ids = new Set<string>();
	for (const item of copy.providerPayload.items) {
		if (item?.type !== "reasoning") continue;
		if (typeof item.encrypted_content === "string" && item.encrypted_content)
			encrypted.add(item.encrypted_content);
		if (typeof item.id === "string" && item.id) ids.add(item.id);
	}
	for (const block of copy.content) {
		if (
			block.type !== "thinking" ||
			typeof block.thinkingSignature !== "string"
		)
			continue;
		let parsed: any;
		try {
			parsed = JSON.parse(block.thinkingSignature);
		} catch {
			continue;
		}
		if (parsed?.type !== "reasoning") continue;
		const covered =
			typeof parsed.encrypted_content === "string" && parsed.encrypted_content
				? encrypted.has(parsed.encrypted_content)
				: typeof parsed.id === "string" && parsed.id
					? ids.has(parsed.id)
					: false;
		if (covered) block.thinkingSignature = undefined;
	}
	// JSON drops the undefined key, as the session file does.
	return JSON.parse(JSON.stringify(copy));
}

/** Short block description: th<len>[S][g] / te<len>[g] / call. */
export function describeBlocks(content: readonly any[]): string {
	return content
		.map((block) => {
			if (block.type === "thinking")
				return `th${block.thinking.length}${block.summary === true ? "S" : block.summary === false ? "s" : ""}${block.thinkingSignature ? "g" : ""}`;
			if (block.type === "text")
				return `te${block.text.length}${block.textSignature ? "g" : ""}`;
			return block.type;
		})
		.join(" ");
}
