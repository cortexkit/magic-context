import { createHash } from "node:crypto";
import { TEMPORAL_MARKER_REPLAY_PATTERN } from "@magic-context/core/hooks/magic-context/temporal-awareness";
import { stableStringify } from "@magic-context/core/shared/stable-json";
import {
	PI_HISTORY_ORIGIN,
	piIsDeveloperHistory,
} from "./pi-dispatch-agent-history";
import { piDateReminderText } from "./pi-dispatch-date-reminder";
import {
	piAppendGlyphNotice,
	piEncodeGlyphText,
	piGlyphEncodedMessages,
	piGlyphNoticeBehind,
	piWithoutGlyphNotice,
} from "./pi-dispatch-glyph";
import { piOmpSkillRow } from "./pi-dispatch-omp-user";
import {
	matchPiRichTextRow,
	piRichTextRowPattern,
} from "./pi-dispatch-rich-text-row";
import {
	type PiPreparedStructure,
	piPreparedUserSources,
} from "./pi-dispatch-structure";
import {
	piWithoutAnyZeroWidth,
	piWithoutZeroWidth,
} from "./pi-dispatch-zero-width";
import {
	piOmpRenderedContent,
	piOmpRenderedTexts,
	piOmpSessionTexts,
} from "./pi-foreign-native-text";
import { PI_FOREIGN_NON_TEXT_ENTRY_TYPES } from "./pi-foreign-omp-kinds";
import {
	piForeignRevision,
	piSameForeignRevision,
} from "./pi-foreign-revision";
import {
	flattenPiRichText,
	piPlainRichTextPartText,
	piUserRowFromRichText,
} from "./rich-text-parts-pi";

export const piForeignRecord = (
	value: unknown,
): Record<string, unknown> | undefined =>
	value && typeof value === "object" && !Array.isArray(value)
		? (value as Record<string, unknown>)
		: undefined;
const STEERING_NOTICE =
	"<system-notice>\nUser interjection during work: priority; supersedes conflicting prior instructions. Re-read; ensure current work reflects user intent.\n</system-notice>\n";

export function piForeignUnwrap(text: string): string {
	const prefix =
		/^(<system-reminder>\nToday: [^\n]+\n<\/system-reminder>)\n{0,2}/u.exec(
			text,
		);
	if (prefix && piDateReminderText(prefix[1]))
		text = text.slice(prefix[0].length);
	if (text.startsWith(STEERING_NOTICE))
		text = text.slice(STEERING_NOTICE.length);
	return text;
}

function canonical(text: string): string {
	return (
		// A zero-width space shows nothing, so a copy of a session message with
		// some added or taken out is still that message.
		piWithoutZeroWidth(piForeignUnwrap(text))
			.replace(/^(?:§\d+§ ?)+/u, "")
			// Unicode mode leaves valid surrogate pairs intact and replaces lone
			// code units exactly as the provider's String.toWellFormed() does.
			.replace(/[\uD800-\uDFFF]/gu, "\ufffd")
	);
}

export function piForeignFirstText(content: unknown): string | undefined {
	if (typeof content === "string") return content;
	if (!Array.isArray(content)) return undefined;
	for (const part of content) {
		const block = piForeignRecord(part);
		if (
			block &&
			typeof block.text === "string" &&
			(block.type === undefined ||
				["text", "input_text", "output_text"].includes(String(block.type)))
		) {
			if (piDateReminderText(block.text)) continue;
			return block.text;
		}
	}
	return undefined;
}

export function piForeignTag(content: unknown): string | undefined {
	const text = piForeignFirstText(content);
	return text === undefined
		? undefined
		: /^§\d+§/u.exec(piForeignUnwrap(text))?.[0];
}

interface PiForeignRendering {
	role: unknown;
	fastText?: string;
	revision: readonly unknown[];
	texts: readonly string[];
	hashes?: readonly string[];
}

export interface PiForeignSessionIndex {
	entries: Map<
		string,
		{
			entry: unknown;
			body: unknown;
			rendering?: PiForeignRendering;
			pass: number;
		}
	>;
	seen: WeakMap<object, PiForeignRendering>;
	expectedTexts: WeakMap<
		object,
		{ rendering: PiForeignRendering; texts: readonly string[] }
	>;
	taggedSources: WeakMap<
		object,
		{ text: string | undefined; tag: string | undefined }
	>;
	sessionFingerprints: Set<string>;
	/** Only current entry renderings retain text keys; old versions retain digests only. */
	currentTexts: Map<string, { hash: string; references: number }>;
	ids: Set<string>;
	pass: number;
	stats: {
		hashes: number;
		renders: number;
		comparisons: number;
		wireHashes: number;
		entries: number;
		reads: number;
	};
}
export function createPiForeignSessionIndex(): PiForeignSessionIndex {
	return {
		entries: new Map(),
		seen: new WeakMap(),
		expectedTexts: new WeakMap(),
		taggedSources: new WeakMap(),
		sessionFingerprints: new Set(),
		currentTexts: new Map(),
		ids: new Set(),
		pass: 0,
		stats: {
			hashes: 0,
			renders: 0,
			comparisons: 0,
			wireHashes: 0,
			entries: 0,
			reads: 0,
		},
	};
}

export interface PiForeignEvidence {
	source: unknown;
	input: readonly unknown[];
	messages?: readonly unknown[];
	prepared?: PiPreparedStructure;
	index: PiForeignSessionIndex;
	tags?: readonly string[];
	untagged?: readonly unknown[];
	preparedTexts?: Set<string>;
	wireFingerprints?: Map<string, string>;
	/** The rendered forms of session user messages that carry rich text. */
	richForms?: PiRichSessionForm[];
}

/**
 * How Oh My Pi 19.4.2+ may send a session user message that carries rich text:
 * the row is built from the list, not from `content`, so its text can hold an
 * element the content does not (`<ATT ...>` for a wrapped paste, `<MDL .../>`
 * for a bound model mention). `tokens` is the list's continued-request model
 * (pi-dispatch-rich-text-row.ts): its exact strings, and for each rendered
 * atom the outline of the element the host renders, that is the element's
 * fixed opening with the atom's id and its fixed closing. `strings` are the
 * list's exact strings in order, for a list holding an atom the host renders
 * in a way that has no such outline (a secret mention, an unknown kind).
 */
type PiRichSessionForm =
	| { tokens: Parameters<typeof matchPiRichTextRow>[0] }
	| { strings: string[] };

const richForms = new WeakMap<object, PiRichSessionForm | null>();

/**
 * How many characters that are not white space a rich message's exact strings
 * must hold together before the message is matched by them alone (a list with
 * an atom that has no outline).
 */
export const PI_RICH_SESSION_CONTENT_MIN_CHARACTERS = 16;

function richSessionForm(message: unknown): PiRichSessionForm | undefined {
	if (!piUserRowFromRichText(message)) return undefined;
	const list = (message as Record<string, unknown>).richText;
	const cached =
		typeof list === "object" ? richForms.get(list as object) : undefined;
	if (cached !== undefined) return cached ?? undefined;
	let form: PiRichSessionForm | null = null;
	const parts = flattenPiRichText(list);
	if (parts.length > 0) {
		const pattern = piRichTextRowPattern({ richText: list });
		if ("tokens" in pattern) form = { tokens: pattern.tokens };
		else {
			const strings: string[] = [];
			let run = "";
			for (const part of parts) {
				const plain = piPlainRichTextPartText(part);
				if (plain !== undefined) run += plain;
				else {
					if (run) strings.push(run);
					run = "";
				}
			}
			if (run) strings.push(run);
			// Strings this short (or none at all, a message that is only a secret
			// mention) occur in almost any text, so they would mark every row
			// another extension adds as session content, for the rest of the
			// session. Such a message identifies no row. The cost: an unprepared
			// copy of it would pass as another extension's row.
			const identifying = strings.reduce(
				(count, string) =>
					count + Array.from(string.replace(/\s/gu, "")).length,
				0,
			);
			if (identifying >= PI_RICH_SESSION_CONTENT_MIN_CHARACTERS)
				form = { strings };
		}
	}
	if (typeof list === "object") richForms.set(list as object, form);
	return form ?? undefined;
}

function collectRichForm(evidence: PiForeignEvidence, message: unknown): void {
	if (!piUserRowFromRichText(message)) return;
	for (const source of new Set([
		message,
		...piGlyphEncodedMessages([message]),
	])) {
		const form = richSessionForm(piWithoutAnyZeroWidth(source));
		if (!form) continue;
		evidence.richForms ??= [];
		evidence.richForms.push(form);
	}
}

/**
 * Whether a candidate's text is a session message in a rendered rich form:
 * the list read from the start of the text (after the host's date reminder and
 * steering notice, with or without the tag label and one time marker the
 * plugin puts in front), with any text behind it (the plugin's hints and reminders). A list
 * whose atom has no outline cannot be read exactly; a candidate holding all
 * of its exact strings in order counts as session content, which fails closed;
 * a list whose strings are too short to identify anything is not matched
 * (richSessionForm).
 */
function richSessionContent(
	evidence: PiForeignEvidence,
	text: string,
): boolean {
	if (!evidence.richForms) return false;
	// The tag label is read off one at a time (at most eight, as stripTagPrefix
	// does), so a message whose own text starts with tag-like notation is still
	// read from its first string.
	const candidates: string[] = [];
	let rest = piWithoutZeroWidth(piForeignWireIdentity(text));
	for (let tags = 0; tags <= 8; tags += 1) {
		candidates.push(rest);
		const marker = TEMPORAL_MARKER_REPLAY_PATTERN.exec(rest);
		if (marker) candidates.push(rest.slice(marker[0].length));
		const tag = /^§\d+§ ?/u.exec(rest);
		if (!tag) break;
		rest = rest.slice(tag[0].length);
	}
	for (const form of evidence.richForms)
		for (const candidate of candidates) {
			if ("tokens" in form) {
				if (
					matchPiRichTextRow(form.tokens, candidate, { prefix: true }) ===
					undefined
				)
					return true;
				continue;
			}
			let at = 0;
			let found = true;
			for (const string of form.strings) {
				const index = candidate.indexOf(string, at);
				if (index < 0) {
					found = false;
					break;
				}
				at = index + string.length;
			}
			if (found) return true;
		}
	return false;
}

/** Capture references only: an ordinary matching dispatch never reads or hashes the session. */
export function piForeignEvidence(
	source: unknown,
	input: readonly unknown[],
	index = createPiForeignSessionIndex(),
): PiForeignEvidence {
	return { source, input, index };
}

export function piProtectPreparedRows(
	evidence: PiForeignEvidence,
	messages: readonly unknown[],
	prepared?: PiPreparedStructure,
): void {
	evidence.messages = messages;
	evidence.prepared = prepared;
}

function texts(
	index: PiForeignSessionIndex,
	value: unknown,
	roleOverride?: string,
	trackEntry = false,
): PiForeignRendering {
	const source = piForeignRecord(value);
	if (!source) throw new Error("unreadable session message");
	try {
		const role = roleOverride ?? source.role;
		const content = source.content;
		const fastText =
			(role === "user" || role === "developer") && typeof content === "string"
				? content
				: undefined;
		const prior = index.seen.get(source);
		// Entry identity is insufficient: native shake/prune replaces fields in
		// place. Recompare their values before reusing a rendering or its hashes.
		if (prior) {
			index.stats.comparisons++;
			if (prior.role === role && fastText !== undefined) {
				index.stats.comparisons++;
				if (prior.fastText === fastText) return prior;
			}
		}
		const revision = piForeignRevision(source, role);
		if (prior && piSameForeignRevision(prior.revision, revision, index.stats))
			return prior;
		const rendered = roleOverride ? { ...source, role: roleOverride } : source;
		if (trackEntry) index.stats.renders++;
		const result = {
			role,
			fastText,
			revision,
			// A model that needs its icons rewritten gets the second form.
			texts: [
				...new Set(
					piOmpSessionTexts(rendered).flatMap((text) => [
						canonical(text),
						canonical(piEncodeGlyphText(text)),
					]),
				),
			],
		};
		index.seen.set(source, result);
		index.expectedTexts.delete(source);
		index.taggedSources.delete(source);
		return result;
	} catch (error) {
		index.seen.delete(source);
		index.expectedTexts.delete(source);
		index.taggedSources.delete(source);
		throw error;
	}
}

export function piForeignPreparedTags(
	evidence: PiForeignEvidence,
): readonly string[] {
	if (evidence.tags) return evidence.tags;
	const tags: string[] = [];
	const untagged: unknown[] = [];
	const sources = evidence.prepared
		? piPreparedUserSources(evidence.prepared)
		: (evidence.messages ?? []);
	for (const message of sources) {
		const row = piForeignRecord(message);
		const text = piForeignFirstText(row?.content);
		const cached = row && evidence.index.taggedSources.get(row);
		const tag =
			cached && cached.text === text ? cached.tag : piForeignTag(text);
		if (row && (!cached || cached.text !== text))
			evidence.index.taggedSources.set(row, { text, tag });
		if (tag) tags.push(tag);
		else untagged.push(message);
	}
	evidence.tags = tags;
	evidence.untagged = untagged;
	return tags;
}

function fingerprint(
	text: string,
	index: PiForeignSessionIndex,
	wire = false,
): string {
	if (wire) index.stats.wireHashes++;
	else index.stats.hashes++;
	return createHash("sha256")
		.update(stableStringify([{ type: "text", text }]))
		.digest("hex");
}

function protectSession(
	index: PiForeignSessionIndex,
	message: unknown,
	roleOverride?: string,
	trackEntry = false,
): PiForeignRendering {
	const rendering = texts(index, message, roleOverride, trackEntry);
	if (!rendering.hashes) {
		rendering.hashes = rendering.texts.map((text) => {
			const current = index.currentTexts.get(text);
			if (current) return current.hash;
			return fingerprint(text, index);
		});
		for (const hash of rendering.hashes) index.sessionFingerprints.add(hash);
	}
	return rendering;
}

function releaseRendering(
	index: PiForeignSessionIndex,
	rendering: PiForeignRendering | undefined,
): void {
	for (const text of rendering?.texts ?? []) {
		const current = index.currentTexts.get(text);
		if (!current) continue;
		if (--current.references === 0) index.currentTexts.delete(text);
	}
}

function retainRendering(
	index: PiForeignSessionIndex,
	rendering: PiForeignRendering | undefined,
): void {
	if (!rendering) return;
	const hashes = rendering.hashes;
	if (!hashes) throw new Error("unhashed session rendering");
	for (const [at, text] of rendering.texts.entries()) {
		const current = index.currentTexts.get(text);
		if (current) current.references++;
		else index.currentTexts.set(text, { hash: hashes[at], references: 1 });
	}
}

function forgetSource(index: PiForeignSessionIndex, source: unknown): void {
	if (!source || typeof source !== "object") return;
	index.seen.delete(source);
	index.expectedTexts.delete(source);
	index.taggedSources.delete(source);
}

/**
 * getEntries is the host's complete session tree, not getBranch's current path.
 * A successful empty/metadata-only result proves that the referenced handler
 * input is the only message source. By dispatch it contains processed messages:
 * the handler commits its output into that array, including a pending first prompt.
 * A failed accessor never substitutes an assumed branch.
 * Oh My Pi also edits entries in place during shake/prune/image removal. Memoize
 * model-visible revisions, not entry identity. Superseded text leaves the current
 * rendering cache; only fingerprints survive. Earlier renderings are protected
 * from the first time this index is built in a process, for that process's life.
 * A restart or an edit before first indexing protects only the current rendering;
 * observing every earlier state would require indexing history on matching
 * passes, which this code avoids.
 */
export function piMaterializeForeignEvidence(
	evidence: PiForeignEvidence,
): boolean {
	try {
		const { index } = evidence;
		index.stats.reads++;
		index.pass++;
		evidence.wireFingerprints = undefined;
		evidence.richForms = undefined;
		const source = piForeignRecord(evidence.source);
		const entries = Array.isArray(evidence.source)
			? evidence.source
			: typeof source?.getEntries === "function"
				? source.getEntries.call(evidence.source)
				: undefined;
		if (!Array.isArray(entries)) return false;
		for (const value of entries) {
			const entry = piForeignRecord(value);
			if (!entry || typeof entry.id !== "string") return false;
			const body = entry.type === "message" ? entry.message : value;
			const prior = index.entries.get(entry.id);
			if (prior?.pass === index.pass) return false;
			let message: unknown;
			let role: string | undefined;
			if (entry.type === "message") message = entry.message ?? null;
			else if (entry.type === "custom_message") {
				message = entry;
				role = "custom";
			} else if (entry.type === "branch_summary") {
				message = entry;
				role = "branchSummary";
			} else if (entry.type === "compaction") {
				message = entry;
				role = "compactionSummary";
			} else if (
				!PI_FOREIGN_NON_TEXT_ENTRY_TYPES.some((type) => type === entry.type)
			)
				return false;
			let rendering: PiForeignRendering | undefined;
			try {
				if (message !== undefined)
					rendering = protectSession(index, message, role, true);
				if (entry.type === "message") collectRichForm(evidence, message);
			} catch (error) {
				releaseRendering(index, prior?.rendering);
				forgetSource(index, prior?.body);
				index.entries.delete(entry.id);
				throw error;
			}
			if (
				prior &&
				prior.entry === value &&
				prior.body === body &&
				prior.rendering === rendering
			) {
				prior.pass = index.pass;
				continue;
			}
			if (prior?.rendering !== rendering) {
				releaseRendering(index, prior?.rendering);
				retainRendering(index, rendering);
			}
			if (prior && prior.body !== body) forgetSource(index, prior.body);
			index.ids.add(entry.id);
			index.entries.set(entry.id, {
				entry: value,
				body,
				rendering,
				pass: index.pass,
			});
			index.stats.entries++;
		}
		if (index.entries.size > entries.length)
			for (const [id, prior] of index.entries)
				if (prior.pass !== index.pass) {
					releaseRendering(index, prior.rendering);
					forgetSource(index, prior.body);
					index.entries.delete(id);
				}
		for (const message of evidence.input) {
			protectSession(index, message);
			collectRichForm(evidence, message);
		}
		piForeignPreparedTags(evidence);
		evidence.preparedTexts = new Set();
		for (const message of evidence.untagged ?? [])
			for (const text of texts(index, message).texts)
				evidence.preparedTexts.add(text);
		return true;
	} catch {
		return false;
	}
}

export function piForeignSessionContent(
	evidence: PiForeignEvidence,
	text: string,
	row: Record<string, unknown>,
): boolean {
	if (
		["id", "messageId", "entryId"].some(
			(key) =>
				typeof row[key] === "string" &&
				evidence.index.ids.has(row[key] as string),
		)
	)
		return true;
	// The notice the host can put behind a text does not make it another message.
	text = piWithoutGlyphNotice(text);
	const key = canonical(text);
	// A session message the host sends from its rich text (Oh My Pi 19.4.2+)
	// reaches the wire in a form its content does not hold.
	if (richSessionContent(evidence, text)) return true;
	let hash =
		evidence.index.currentTexts.get(key)?.hash ??
		evidence.wireFingerprints?.get(key);
	if (!hash) {
		// Old renderings retain only fingerprints. Hash a bounded candidate once
		// per dispatch to compare it with those historical identities.
		hash = fingerprint(key, evidence.index, true);
		evidence.wireFingerprints ??= new Map();
		evidence.wireFingerprints.set(key, hash);
	}
	return evidence.index.sessionFingerprints.has(hash);
}

export function piForeignPreparedContent(
	evidence: PiForeignEvidence,
	text: string,
): boolean {
	return evidence.preparedTexts?.has(canonical(text)) ?? false;
}

/** Whole-row text variants bind a prepared slot; individual fragments never do. */
export function piForeignExpectedTexts(
	evidence: PiForeignEvidence,
	source: unknown,
): readonly string[] {
	const row = piForeignRecord(source);
	if (!row) return [];
	const origin = Reflect.get(row, PI_HISTORY_ORIGIN) ?? row;
	const rendering = texts(evidence.index, origin);
	const prior = evidence.index.expectedTexts.get(row);
	if (prior?.rendering === rendering) return prior.texts;
	const notice = piGlyphNoticeBehind(row);
	const values = piOmpRenderedTexts(origin)
		.map((text) =>
			notice === undefined ? text : piAppendGlyphNotice(text, notice),
		)
		.map(piForeignWireIdentity);
	evidence.index.expectedTexts.set(row, { rendering, texts: values });
	return values;
}

/**
 * Whether `text` is the row the host builds from a skill prompt's rich text
 * with an attachment in it, whose rendering is known only in outline.
 */
export function piForeignSkillRowMatches(
	source: unknown,
	text: string,
): boolean {
	const row = piForeignRecord(source);
	const skill =
		row &&
		piOmpSkillRow(
			(Reflect.get(row, PI_HISTORY_ORIGIN) ?? row) as Record<string, unknown>,
		);
	if (!skill) return false;
	const pattern = piRichTextRowPattern(skill);
	return (
		"tokens" in pattern &&
		matchPiRichTextRow(pattern.tokens, text) === undefined
	);
}

export function piForeignWireIdentity(text: string): string {
	return piForeignUnwrap(text).replace(/[\uD800-\uDFFF]/gu, "\ufffd");
}

/** A wire image/reasoning row cannot be assigned to a prepared text-only slot. */
export function piForeignExpectedTextOnly(
	source: unknown,
	wireRole?: unknown,
): boolean {
	const row = piForeignRecord(source);
	if (!row) return true;
	// Normalized user slots can originate in developer history. Preserve their
	// real higher-priority wire role without allowing an image to borrow a text slot.
	if (
		(wireRole === "developer" || wireRole === "system") &&
		piIsDeveloperHistory(row)
	)
		return false;
	const content = piOmpRenderedContent(
		Reflect.get(row, PI_HISTORY_ORIGIN) ?? row,
	);
	return (
		typeof content === "string" ||
		(Array.isArray(content) &&
			content.every(
				(part) =>
					piForeignRecord(part)?.type === "text" &&
					typeof piForeignRecord(part)?.text === "string",
			))
	);
}

/** Instrument actual SHA calls and entry reads, rather than inferring laziness from timing. */
export function piForeignEvidenceStats(
	evidence: PiForeignEvidence,
): Readonly<PiForeignSessionIndex["stats"]> {
	return evidence.index.stats;
}
