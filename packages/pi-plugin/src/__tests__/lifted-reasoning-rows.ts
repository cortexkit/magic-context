// Oh My Pi lifts reasoning a model wrote inline in its reply into a thinking
// block of its own and keeps the original text in the stored Responses item.
// Each row below is one relation measured on a real Oh My Pi 19.4.2 host with
// the mock provider: the blocks the host made and the stored item text.
export const ID = "msg_1067_inline";
export const R = "Inline fixture reasoning";
export const S = "Second fixture thought";
export const V = "Visible fixture answer 🙂";
export const F = "First visible ";

export const signature = (phase?: string) =>
	JSON.stringify(phase ? { v: 1, id: ID, phase } : { v: 1, id: ID });
/** The provider's own reasoning block as the live message carries it. */
export const providerSummary = {
	type: "thinking",
	thinking: "Provider summary",
	thinkingSignature: '{"type":"reasoning","id":"rs_1067_inline"}',
	summary: true,
};
/** The same block on 17.1.7 and 18.2.6 after a restart: no signature, no summary key. */
export const restartedSummary = {
	type: "thinking",
	thinking: "Provider summary",
};
export const lifted = (thinking: string) => ({ type: "thinking", thinking });
export const text = (value: string, phase?: string) => ({
	type: "text",
	text: value,
	textSignature: signature(phase),
});
export const call = {
	type: "toolCall",
	id: "call_1|fc_1",
	name: "read",
	arguments: {},
};

export function items(itemText: string, phase?: string) {
	return [
		{ type: "reasoning", id: "rs_1067_inline", summary: [] },
		{
			type: "message",
			role: "assistant",
			id: ID,
			...(phase ? { phase } : {}),
			content: [{ type: "output_text", text: itemText, annotations: [] }],
		},
		{ type: "function_call", id: "fc_1", call_id: "call_1", name: "read" },
	];
}

export type LiftedRow = { name: string; content: unknown[]; item: string };

/**
 * One row per reply shape recorded from a real Oh My Pi host: the message
 * blocks the host built (`content`) and the reply text it stored for replay
 * (`item`), both exactly as the host produced them.
 */
export const LIFTED_ROWS: LiftedRow[] = [
	{
		name: "think at start",
		content: [providerSummary, lifted(R), text(V), call],
		item: `<think>${R}</think>${V}`,
	},
	{
		name: "thinking at start (reporter)",
		content: [providerSummary, lifted(R), text(V), call],
		item: `<thinking>${R}</thinking>${V}`,
	},
	{
		name: "multi-line span",
		content: [providerSummary, lifted(`Inline\nfixture\nreasoning`), text(V)],
		item: `<thinking>Inline\nfixture\nreasoning</thinking>${V}`,
	},
	{
		name: "span in the middle",
		content: [providerSummary, text(F), lifted(R), text(V), call],
		item: `${F}<thinking>${R}</thinking>${V}`,
	},
	{
		name: "span at the end",
		content: [providerSummary, text(V), lifted(R), call],
		item: `${V}<thinking>${R}</thinking>`,
	},
	{
		name: "unclosed at the end",
		content: [providerSummary, text(V), lifted(R), call],
		item: `${V}<thinking>${R}`,
	},
	{
		name: "two adjacent spans",
		content: [providerSummary, lifted(R + S), text(V), call],
		item: `<thinking>${R}</thinking><think>${S}</think>${V}`,
	},
	{
		name: "two spans separated by text",
		content: [providerSummary, lifted(R), text(F), lifted(S), text(V), call],
		item: `<thinking>${R}</thinking>${F}<think>${S}</think>${V}`,
	},
	{
		name: "whitespace kept everywhere",
		content: [
			providerSummary,
			text(" \n"),
			lifted(`  ${R}  \n`),
			text(` \n\n${V}  \n`),
		],
		item: ` \n<thinking>  ${R}  \n</thinking> \n\n${V}  \n`,
	},
	{
		name: "scratchpad",
		content: [providerSummary, lifted(R), text(V)],
		item: `<scratchpad>${R}</scratchpad>${V}`,
	},
	{
		name: "thinking fence",
		content: [providerSummary, lifted(`${R}\n`), text(`\n${V}`)],
		item: `\`\`\`thinking\n${R}\n\`\`\`\n${V}`,
	},
	{
		name: "gemma channel",
		content: [providerSummary, lifted(R), text(V)],
		item: `<|channel>thought\n${R}<channel|>${V}`,
	},
	{
		name: "harmony bare",
		content: [providerSummary, lifted(R), text(V)],
		item: `<|channel|>analysis<|message|>${R}<|end|>${V}`,
	},
	{
		name: "harmony rendered",
		content: [providerSummary, lifted(R), text(V)],
		item: `<|start|>assistant<|channel|>analysis<|message|>${R}<|end|>${V}`,
	},
	{
		name: "bare </think> as the only content: lifted",
		content: [lifted(R), text(V), call],
		item: `${R}</think>${V}`,
	},
	{
		name: "bare </think> after provider reasoning: tag deleted",
		content: [providerSummary, text(R + V), call],
		item: `${R}</think>${V}`,
	},
];
