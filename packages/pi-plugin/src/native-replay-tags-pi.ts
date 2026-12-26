import type { ContextDatabase } from "@magic-context/core/features/magic-context/storage";
import {
	readReplayEnvelope,
	updateReplayDocument,
} from "@magic-context/core/features/magic-context/storage-replay-document";
import { isRecord } from "@magic-context/core/shared/record-type-guard";
import { nativeResponseTagStripKey } from "./native-replay-tag-provenance-pi";
import { piResponsesNativeBlockLabels } from "./pi-dispatch-responses-history";

const CUTOFF = "piResponsesUnlabelledThroughTag";
const LEGACY_STRIPS = "piResponsesTagStrips";
const LABEL = /^§([1-9]\d*)§ /u;
const COPIED_LABELS = /^(?:§\d+§ )+/u;

export function piLabelsResponsesApi(api: unknown): boolean {
	return (
		api === "openai-responses" ||
		api === "openai-codex-responses" ||
		api === "azure-openai-responses"
	);
}

function nativePayload(message: unknown) {
	if (
		!isRecord(message) ||
		message.role !== "assistant" ||
		!piLabelsResponsesApi(message.api)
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
	return { message, payload, items: payload.items as unknown[] };
}

function firstOutput(value: unknown) {
	if (
		!isRecord(value) ||
		value.type !== "message" ||
		value.role !== "assistant" ||
		!Array.isArray(value.content)
	)
		return;
	const content: unknown[] = value.content;
	const index = content.findIndex(
		(part) => isRecord(part) && part.type === "output_text",
	);
	const part = content[index];
	if (!isRecord(part) || typeof part.text !== "string") return;
	return { item: value, content, index, part, text: part.text };
}

function cutoffIn(
	document: ReturnType<typeof readReplayEnvelope>,
): number | undefined {
	const value = document[CUTOFF];
	if (value === undefined) return;
	if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0)
		throw new Error("Invalid Responses assistant label cutoff");
	return value;
}

/** An old build can have left a model-written number in the native item or stripped it. */
function legacyText(
	output: NonNullable<ReturnType<typeof firstOutput>>,
	strips: ReadonlySet<unknown>,
): string {
	return output.content.length === 1 &&
		(output.item.phase === undefined ||
			output.item.phase === "commentary" ||
			output.item.phase === "final_answer") &&
		COPIED_LABELS.test(output.text) &&
		strips.has(
			nativeResponseTagStripKey(output.item.id, output.item.phase, output.text),
		)
		? output.text.replace(/^§\d+§ /u, "")
		: output.text;
}

export interface PiNativeLabelPlan {
	replacements: ReadonlyMap<number, Record<string, unknown>>;
	rebuilt: boolean;
	/** Persist as part of saving the prepared request for the session's transcript. */
	publication?: { observed: number | undefined; next: number };
}

export function preparePiNativeResponseTags(args: {
	db: ContextDatabase;
	sessionId: string;
	messages: readonly unknown[];
	mayRebuild: boolean;
	tagging: boolean;
}): PiNativeLabelPlan {
	const replacements = new Map<number, Record<string, unknown>>();
	let observed: number | undefined;
	let strips: ReadonlySet<unknown>;
	try {
		const document = readReplayEnvelope(args.db, args.sessionId);
		observed = cutoffIn(document);
		const old = document[LEGACY_STRIPS];
		if (
			old !== undefined &&
			(!Array.isArray(old) ||
				old.some(
					(key) => typeof key !== "string" || !/^[a-f0-9]{64}$/u.test(key),
				))
		)
			return { replacements, rebuilt: false };
		strips = new Set(old as string[] | undefined);
	} catch {
		// An unreadable envelope cannot prove what bytes the last request used.
		return { replacements, rebuilt: false };
	}
	const replies = args.messages.flatMap((message, index) => {
		const native = nativePayload(message);
		if (!native) return [];
		return [{ ...native, index }];
	});
	let cutoff = observed ?? 0;
	if (observed === undefined) {
		// If the newest reply already went out, adding its label only rewrites
		// that reply and its tail. Keep older replies unchanged until a rebuild.
		let seenNewest = false;
		for (let index = args.messages.length - 1; index >= 0; index--) {
			const message = args.messages[index];
			if (!isRecord(message) || message.role !== "assistant") continue;
			if (!seenNewest) {
				seenNewest = true;
				continue;
			}
			if (!Array.isArray(message.content)) continue;
			for (const block of message.content) {
				const label =
					isRecord(block) &&
					block.type === "text" &&
					typeof block.text === "string"
						? LABEL.exec(block.text)?.[1]
						: undefined;
				if (label !== undefined && Number.isSafeInteger(Number(label)))
					cutoff = Math.max(cutoff, Number(label));
			}
		}
	}
	const release = args.mayRebuild && args.tagging;
	const next = release ? 0 : cutoff;
	let rebuilt = false;
	for (const reply of replies) {
		let changed = false;
		const labels = args.tagging
			? piResponsesNativeBlockLabels(reply.message)
			: undefined;
		const items = reply.items.map((item, index) => {
			const output = firstOutput(item);
			if (!output) return item;
			const label = labels?.get(index);
			const tag = label ? Number(LABEL.exec(label)?.[1]) : 0;
			const original =
				observed !== 0 &&
				strips.size > 0 &&
				reply.items.filter(
					(other) =>
						isRecord(other) &&
						other.id === output.item.id &&
						other.phase === output.item.phase,
				).length === 1
					? legacyText(output, strips)
					: output.text;
			const text =
				label && tag > next
					? label + output.text.replace(COPIED_LABELS, "")
					: release
						? output.text
						: original;
			if (tag > 0 && tag <= cutoff && text !== original) rebuilt = true;
			if (text === output.text) return item;
			changed = true;
			const content = output.content.slice();
			content[output.index] = { ...output.part, text };
			return { ...output.item, content };
		});
		if (changed)
			replacements.set(reply.index, {
				...reply.message,
				providerPayload: { ...reply.payload, items },
			});
	}
	return {
		replacements,
		rebuilt,
		// With no native replies yet, there is no label policy to save with this request.
		publication:
			args.tagging &&
			((observed !== next && (observed !== undefined || replies.length > 0)) ||
				(release && strips.size > 0))
				? { observed, next }
				: undefined,
	};
}

export function publishPiNativeResponseTags(
	db: ContextDatabase,
	sessionId: string,
	{ observed, next }: NonNullable<PiNativeLabelPlan["publication"]>,
): boolean {
	let currentMatches = false;
	const written = updateReplayDocument(db, sessionId, (doc) => {
		const current = cutoffIn(doc);
		currentMatches = current === observed || current === next;
		if (!currentMatches) return false;
		doc.version = 2;
		doc[CUTOFF] = next;
		if (next === 0) delete doc[LEGACY_STRIPS];
		return true;
	});
	return written && currentMatches;
}
