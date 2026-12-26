import type { ContextDatabase } from "@magic-context/core/features/magic-context/storage";
import {
	readReplayEnvelope,
	updateReplayDocument,
} from "@magic-context/core/features/magic-context/storage-replay-document";
import {
	type LkgSlot,
	lkgFieldsMatchDigest,
} from "@magic-context/core/hooks/magic-context/lkg-slot";
import { isRecord } from "@magic-context/core/shared/record-type-guard";
import { nativeResponseTagStripKey } from "./native-replay-tag-provenance-pi";
import { piResponsesNativeBlockLabels } from "./pi-dispatch-responses-history";
import type { PiLkgPassSnapshot } from "./pi-lkg";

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

/** A saved copy from a different branch or model cannot establish native replay bytes. */
function verifiedLabelAnchor(
	previous: LkgSlot | null | undefined,
	input: PiLkgPassSnapshot | undefined,
): number | undefined {
	if (
		!previous ||
		!input ||
		input.replayAnchorInputIndex === null ||
		input.modelKey !== previous.modelKey ||
		input.providerKey !== previous.providerKey
	)
		return;
	const anchor = input.replayAnchorInputIndex;
	if (input.inputs[anchor]?.id !== previous.lastInputMessageId) return;
	const start = previous.inputIdSeq.indexOf(input.inputs[0]?.id ?? "");
	if (start < 0 || previous.inputIdSeq.length - start !== anchor + 1) return;
	for (let i = 0; i <= anchor; i++) {
		if (
			input.inputs[i].id !== previous.inputIdSeq[start + i] ||
			!lkgFieldsMatchDigest(
				input.inputs[i].fields,
				previous.inputContentDigests[start + i],
			)
		)
			return;
	}
	return anchor;
}

/** Match the saved input to the current branch before treating the assistant after it as new. */
export function newPiNativeLabelEntry(
	previous: LkgSlot | undefined,
	input: PiLkgPassSnapshot | undefined,
	latestAssistant: string | undefined,
): string | undefined {
	const anchor = verifiedLabelAnchor(previous, input);
	return anchor !== undefined &&
		input?.inputs[anchor + 1]?.id === latestAssistant
		? latestAssistant
		: undefined;
}

function savedNativeLabels(
	previous: LkgSlot | undefined,
	input: PiLkgPassSnapshot | undefined,
): ReadonlyMap<string, unknown> | undefined {
	if (
		!previous?.piOutputEntryIds ||
		verifiedLabelAnchor(previous, input) === undefined
	)
		return;
	try {
		const output: unknown = JSON.parse(previous.jsonPrefix);
		if (
			Array.isArray(output) &&
			output.length === previous.piOutputEntryIds.length
		)
			return new Map(
				previous.piOutputEntryIds.flatMap((id, index) =>
					id ? [[id, output[index]]] : [],
				),
			);
	} catch {
		// A saved request that cannot be read is not evidence that a label was sent.
	}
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
	/** The previous label policy, used for saved retries until the rebuild is admitted. */
	heldReplacements?: ReadonlyMap<number, Record<string, unknown>>;
	rebuilt: boolean;
	/** An older saved copy proved that a previous build resumed unlabelled replay. */
	observedLegacyCutoff?: number;
	/** Persist only after the actual main request qualifies as sent. */
	publication?: { observed: number | undefined; next: number };
}

export function preparePiNativeResponseTags(args: {
	db: ContextDatabase;
	sessionId: string;
	messages: readonly unknown[];
	entryId: (message: Record<string, unknown>) => string | undefined;
	clearlyNew?: () => string | undefined;
	saved?: LkgSlot;
	input?: PiLkgPassSnapshot;
	opening?: boolean;
	mayRebuild: boolean;
	tagging: boolean;
	/** A cutoff already known in this process but not necessarily written yet. */
	knownCutoff?: number;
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
		const labels = args.tagging
			? piResponsesNativeBlockLabels(native.message)
			: undefined;
		return [{ ...native, index, labels }];
	});
	// An older version can start recording copied-label removals again after a downgrade.
	const prior =
		args.knownCutoff ??
		(observed === 0 && strips.size > 0 ? undefined : observed);
	const saved =
		(prior === 0 && !args.opening) || !args.tagging
			? undefined
			: savedNativeLabels(args.saved, args.input);
	const savedItemsFor = (message: Record<string, unknown>) => {
		const entryId = args.entryId(message);
		return entryId && saved
			? nativePayload(saved.get(entryId))?.items
			: undefined;
	};
	let cutoff = prior ?? 0;
	let observedLegacyCutoff: number | undefined;
	if (
		args.opening &&
		saved &&
		observed === 0 &&
		args.knownCutoff === undefined
	) {
		// A downgrade can leave a zero cutoff behind. Only an exact saved native
		// item on this branch, without the prepared label, can override it.
		for (const reply of replies) {
			const priorItems = savedItemsFor(reply.message);
			if (!priorItems) continue;
			for (const [index, label] of reply.labels ?? []) {
				const current = firstOutput(reply.items[index]);
				const earlier = firstOutput(priorItems[index]);
				if (
					current &&
					earlier &&
					earlier.item.id === current.item.id &&
					earlier.item.phase === current.item.phase &&
					earlier.text !== label + current.text.replace(COPIED_LABELS, "") &&
					earlier.text.replace(COPIED_LABELS, "") ===
						current.text.replace(COPIED_LABELS, "")
				)
					cutoff = Math.max(cutoff, Number(LABEL.exec(label)?.[1]));
			}
		}
		if (cutoff > 0) observedLegacyCutoff = cutoff;
	}
	if (prior === undefined) {
		// Without a known cutoff, only the assistant immediately after the
		// validated saved input is provably new. An earlier or unaligned reply may
		// already be in the provider's cache, even if its number was just assigned.
		const newEntry = args.clearlyNew?.();
		for (const reply of replies) {
			if (newEntry !== undefined && args.entryId(reply.message) === newEntry)
				continue;
			if (!Array.isArray(reply.message.content)) continue;
			for (const block of reply.message.content) {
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
	const next = args.mayRebuild && args.tagging ? 0 : cutoff;
	const heldReplacements = new Map<number, Record<string, unknown>>();
	for (const reply of replies) {
		let changed = false;
		const heldItems = new Map<number, unknown>();
		const priorItems = savedItemsFor(reply.message);
		const copyWithItems = (items: unknown[]) => ({
			...reply.message,
			providerPayload: { ...reply.payload, items },
		});
		const items = reply.items.map((item, index) => {
			const output = firstOutput(item);
			if (!output) return item;
			const label = reply.labels?.get(index);
			const tag = label ? Number(LABEL.exec(label)?.[1]) : 0;
			const original =
				strips.size > 0 &&
				reply.items.filter(
					(other) =>
						isRecord(other) &&
						other.id === output.item.id &&
						other.phase === output.item.phase,
				).length === 1
					? legacyText(output, strips)
					: output.text;
			const labelled = label
				? label + output.text.replace(COPIED_LABELS, "")
				: undefined;
			const savedOutput = priorItems
				? firstOutput(priorItems[index])
				: undefined;
			const replaySavedLabel =
				labelled !== undefined &&
				savedOutput?.text === labelled &&
				savedOutput.item.id === output.item.id &&
				savedOutput.item.phase === output.item.phase;
			const text =
				labelled !== undefined && (tag > next || replaySavedLabel)
					? labelled
					: args.mayRebuild && args.tagging
						? output.text
						: original;
			const withText = (text: string) => {
				if (text === output.text) return item;
				const content = output.content.slice();
				content[output.index] = { ...output.part, text };
				return { ...output.item, content };
			};
			if (tag > 0 && tag <= cutoff && text !== original && !replaySavedLabel)
				heldItems.set(index, withText(original));
			if (text === output.text) return item;
			changed = true;
			return withText(text);
		});
		if (changed) replacements.set(reply.index, copyWithItems(items));
		if (heldItems.size > 0)
			heldReplacements.set(
				reply.index,
				copyWithItems(items.map((item, index) => heldItems.get(index) ?? item)),
			);
	}
	return {
		replacements,
		heldReplacements,
		rebuilt: heldReplacements.size > 0,
		observedLegacyCutoff,
		publication:
			args.tagging && (observed !== next || (next === 0 && strips.size > 0))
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
