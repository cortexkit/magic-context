import { isRecord } from "@magic-context/core/shared/record-type-guard";
import {
	matchLiftedMessage,
	matchLiftedSpanAcrossItems,
} from "./lifted-reasoning-pi";
import {
	hookCleanedTextMatchesBlock,
	nativeTextMatchesBlock,
} from "./native-replay-pi";
import {
	concatenateOutputText,
	isPiDropPlaceholder,
	isPiResponsesTextPhase,
} from "./pi-responses-output-text";

const LABEL = /^§[1-9]\d*§ /u;
const COPIED_LABELS = /^(?:§\d+§ )+/u;

export function piLabelsResponsesApi(api: unknown): boolean {
	return (
		api === "openai-responses" ||
		api === "openai-codex-responses" ||
		api === "azure-openai-responses"
	);
}

function identity(value: Record<string, unknown>): string | undefined {
	if (
		typeof value.id === "string" &&
		value.id.length > 0 &&
		(value.phase === undefined || isPiResponsesTextPhase(value.phase))
	)
		return JSON.stringify([value.id, value.phase]);
}

function signature(block: Record<string, unknown>): string | undefined {
	if (typeof block.textSignature !== "string") return;
	try {
		const value: unknown = JSON.parse(block.textSignature);
		if (isRecord(value) && value.v === 1) return identity(value);
	} catch {}
}

function withLabel(
	item: Record<string, unknown>,
	remove: number,
	label: string,
) {
	let remaining = remove;
	const content = (item.content as Record<string, unknown>[]).map(
		(part, index) => {
			const text = part.text as string;
			const cut = Math.min(remaining, text.length);
			remaining -= cut;
			const insert = index === 0 ? label : "";
			const next = insert + text.slice(cut);
			if (next === text) return part;
			const annotations = Array.isArray(part.annotations)
				? part.annotations.map((annotation: unknown) => {
						if (!isRecord(annotation)) return annotation;
						const { start_index, end_index } = annotation;
						if (
							typeof start_index !== "number" ||
							typeof end_index !== "number"
						)
							return annotation;
						return {
							...annotation,
							start_index: insert.length + Math.max(0, start_index - cut),
							end_index: insert.length + Math.max(0, end_index - cut),
						};
					})
				: part.annotations;
			return {
				...part,
				...(annotations !== undefined && { annotations }),
				text: next,
			};
		},
	);
	return { ...item, content };
}

/** Copy any prepared text labels into the native items they belong to. */
export function labelPiNativeResponse(
	message: unknown,
): Record<string, unknown> | undefined {
	if (
		!isRecord(message) ||
		message.role !== "assistant" ||
		!piLabelsResponsesApi(message.api) ||
		!Array.isArray(message.content)
	)
		return;
	const payload = message.providerPayload;
	if (
		!isRecord(payload) ||
		payload.type !== "openaiResponsesHistory" ||
		payload.dt !== true ||
		!Array.isArray(payload.items)
	)
		return;
	const items: unknown[] = payload.items;
	const blocks = (message.content as unknown[]).flatMap((value, index) => {
		if (
			!isRecord(value) ||
			value.type !== "text" ||
			typeof value.text !== "string"
		)
			return [];
		return [
			{
				value,
				index,
				text: value.text,
				id: signature(value),
				label: LABEL.exec(value.text)?.[0],
			},
		];
	});
	if (!blocks.some((block) => block.label)) return;
	const slots = items.flatMap((item, index) => {
		if (!isRecord(item) || item.type !== "message" || item.role !== "assistant")
			return [];
		const text = Array.isArray(item.content)
			? concatenateOutputText(item.content)
			: undefined;
		return [
			{
				item,
				index,
				text,
				id: identity(item),
				remove: text?.match(COPIED_LABELS)?.[0].length ?? 0,
			},
		];
	});
	const replacements = new Map<number, unknown>();
	const paired = new Set<number>();
	const label = (slot: (typeof slots)[number], prefix: string | undefined) => {
		if (
			prefix &&
			slot.text !== undefined &&
			!isPiDropPlaceholder(slot.text) &&
			slot.text !== prefix + slot.text.slice(slot.remove)
		)
			replacements.set(slot.index, withLabel(slot.item, slot.remove, prefix));
	};
	// Signed blocks name a unique item by id and phase. A block whose signature
	// was removed can bind by order only if every text slot matches, including
	// the host hook's cleanup for unsigned text.
	const ordered =
		slots.length === blocks.length &&
		blocks.every((block, index) => {
			const slot = slots[index];
			return (
				slot.text !== undefined &&
				(block.id !== undefined
					? block.id === slot.id
					: !("textSignature" in block.value) &&
						(block.text === slot.text ||
							hookCleanedTextMatchesBlock(slot.text, block.text)))
			);
		});
	for (const [index, block] of blocks.entries()) {
		if (!block.label) continue;
		const candidates =
			block.id === undefined
				? ordered
					? [slots[index]]
					: []
				: slots.filter((slot) => slot.id === block.id);
		if (
			candidates.length !== 1 ||
			(block.id !== undefined &&
				blocks.some((other) => other !== block && other.id === block.id))
		)
			continue;
		const [slot] = candidates;
		if (
			slot.text === undefined ||
			(block.id !== undefined &&
				!nativeTextMatchesBlock(slot.text.slice(slot.remove), block.text))
		)
			continue;
		paired.add(block.index);
		label(slot, block.label);
	}
	// When inline reasoning spans items, the parser can prove which item owns
	// the visible block without equating its text to the whole native item.
	if (
		blocks.some((block) => block.label && !paired.has(block.index)) &&
		message.content.some(
			(block: unknown) => isRecord(block) && block.type === "thinking",
		)
	) {
		const matches =
			matchLiftedMessage(
				message.content,
				items,
				typeof message.provider === "string" ? message.provider : undefined,
			) ?? matchLiftedSpanAcrossItems(message.content, items)?.matches;
		for (const match of matches ?? []) {
			const slot = slots.find((slot) => slot.index === match.itemIndex);
			const prefixes = new Set(
				match.textBlocks.map(
					(index) => blocks.find((block) => block.index === index)?.label,
				),
			);
			if (slot && prefixes.size === 1) label(slot, [...prefixes][0]);
		}
	}
	if (replacements.size)
		return {
			...message,
			providerPayload: {
				...payload,
				items: items.map((item, index) => replacements.get(index) ?? item),
			},
		};
}
