/**
 * Compare one merged Kiro message string with the texts prepared for it.
 *
 * Kiro joins neighbouring user messages into a single string, so a missing,
 * old or added message can be found only by reading that string from start to
 * end. Texts this plugin returned must be there byte for byte and in order.
 * Rows Oh My Pi writes itself are recognised by their frame (opening and
 * closing tag, or fixed first line), never by the wording inside. Anything
 * else is left-over text and fails.
 */

import { piHoldsGlyphToken } from "./pi-dispatch-glyph";

/** One expected piece of a merged string; whitespace between pieces is free. */
export type PiKiroToken =
	/** Text this plugin returned to the host. */
	| { own: string }
	/** Fixed host text. */
	| { literal: string }
	/** Host wording that varies in a known way; the expression must be sticky. */
	| { pattern: RegExp }
	/** A host row: its opening text, free wording, its closing text. */
	| { open: string; close: string }
	/** Exactly one of these sequences. */
	| { any: readonly (readonly PiKiroToken[])[] }
	/** Zero or more rows the host inserts between messages. */
	| { hostRows: true };

/** Where a string differs. Holds positions, lengths and a kind, never text. */
export interface PiKiroTextFailure {
	kind:
		| "missing prepared text"
		| "changed prepared text"
		| "unexplained text"
		| "missing host row"
		| "replaced text (Oh My Pi's secrets file has a custom replace entry, or something else swapped part of a prepared text)"
		| "search limit";
	at: number;
	length: number;
}

interface Node {
	token: PiKiroToken;
	next?: Node;
}

interface HiddenSecret {
	text: string;
	index: number;
	/** pi-ai's fixed notes stand for any secret of their kind, not for one value. */
	shared: boolean;
}

// Oh My Pi hides secrets after the context hook, with a key this plugin does
// not have. Its tokens have one fixed form: `$$NAME_BASE:HINT$$`, with NAME
// and HINT optional (pi-coding-agent src/secrets/placeholder.ts PLACEHOLDER_RE
// and buildPlaceholder). pi-ai's credential scan writes one of five fixed
// notes (src/providers/transform-messages.ts redactCredentialText). Both are
// the same in 18.22.2, 19.4.2, 19.8.6 and 19.8.8. A custom replacement from
// the user's secrets file has no recognisable form and is not accepted.
const HIDDEN_SECRET =
	/\$\$(?:[A-Z0-9]+_)?[A-Z0-9]{4,}(?::[ULCM])?\$\$|\[(?:github_|gitlab_|anthropic_|openai_)?token_redacted\]/g;
// Attachment and model references share the `$$...$$` form but hide nothing.
const ATTACHMENT_REFERENCE = /^\$\$(?:IMG|VID|AUD|ATT|MDL|SEC)[1-9][0-9]*\$\$$/;
const MAX_SECRET_UNITS = 4096;
const MAX_STEPS = 20_000;
const MAX_CLOSERS = 64;
const MAX_STARTS = 64;
const PROBE_UNITS = 24;

// The rows Oh My Pi can insert between any two messages after the context
// hook: the date/cwd reminder (src/session/date-cwd-reminder.ts) and the late
// image-description notice (src/prompts/system/image-description-notice.md).
const HOST_ROWS = [
	{ open: "<system-reminder>", close: "</system-reminder>" },
	{
		open: "<system-notice>\nDescriptions are now available",
		close: "</system-notice>",
	},
] as const;

/**
 * Up to 19.3.0 the converter joins messages with prompt.render, which reformats
 * the whole joined text: trailing whitespace, blank-line runs, table padding
 * and separator widths (formatAfterInterpolation in pi-dispatch-omp-user.ts).
 * Whether a line is reformatted depends on the code fences before it, so both
 * sides are compared without the characters that step can change.
 */
export function piKiroLayoutFree(text: string): string {
	return text.replace(/\s+/g, "").replace(/-+/g, "-").replace(/\|+/g, "|");
}

/**
 * Undefined when `wire` reads as `tokens`.
 *
 * `hostArea` allows any text in front of the first token: the converter puts
 * the system prompt there, and another extension may have changed it.
 * `secrets` binds each hidden-secret token to the text it stands for, across
 * all strings of one request. `onHostArea` receives the text in front of the
 * first token when the string matches.
 */
export function matchPiKiroText(
	wireText: string,
	tokens: readonly PiKiroToken[],
	options: {
		hostArea: boolean;
		layoutFree: boolean;
		secrets: Map<string, string>;
		onHostArea?: (text: string) => void;
	},
): PiKiroTextFailure | undefined {
	const layout = options.layoutFree
		? piKiroLayoutFree
		: (text: string) => text.trim();
	const wire = layout(wireText);
	const hidden: HiddenSecret[] = [...wire.matchAll(HIDDEN_SECRET)]
		.filter((match) => !ATTACHMENT_REFERENCE.test(match[0]))
		.map((match) => ({
			text: match[0],
			index: match.index,
			shared: match[0].startsWith("["),
		}));
	let steps = 0;
	let furthest = -1;
	let failure: PiKiroTextFailure | undefined;
	let failedText: { text: string; offset: number } | undefined;
	const tick = () => {
		if (++steps > MAX_STEPS) throw new RangeError("Kiro text search limit");
	};
	const fail = (
		at: number,
		next: PiKiroTextFailure,
		text?: { text: string; offset: number },
	) => {
		if (at > furthest) {
			furthest = at;
			failure = next;
			failedText = text;
		}
		return false;
	};
	const skip = (at: number) => {
		let position = at;
		while (position < wire.length && /\s/.test(wire[position])) position++;
		return position;
	};
	const nextHidden = (at: number) => hidden.find((entry) => entry.index >= at);

	/** Read `text` from `from` at `at`; a hidden secret stands for a piece of it. */
	const matchKiroOwn = (
		text: string,
		from: number,
		at: number,
		done: (end: number) => boolean,
	): boolean => {
		tick();
		if (wire.startsWith(text.slice(from), at))
			return done(at + text.length - from);
		let shared = 0;
		while (
			from + shared < text.length &&
			at + shared < wire.length &&
			text.charCodeAt(from + shared) === wire.charCodeAt(at + shared)
		)
			shared++;
		const token = nextHidden(at);
		if (!token || token.index > at + shared)
			return fail(
				at + shared,
				{
					kind: "changed prepared text",
					at: at + shared,
					length: text.length - from - shared,
				},
				{ text, offset: from + shared },
			);
		const start = from + token.index - at;
		const after = token.index + token.text.length;
		// The prepared text can hold the same characters itself.
		if (
			text.startsWith(token.text, start) &&
			matchKiroOwn(text, start + token.text.length, after, done)
		)
			return true;
		const following = nextHidden(after)?.index ?? wire.length;
		const limit = Math.min(text.length, start + MAX_SECRET_UNITS);
		for (let end = start + 1; end <= limit; end++) {
			const probe = Math.min(PROBE_UNITS, text.length - end, following - after);
			if (!wire.startsWith(text.slice(end, end + probe), after)) continue;
			const piece = piKiroLayoutFree(text.slice(start, end));
			if (!piece) continue;
			const bound = token.shared ? undefined : options.secrets.get(token.text);
			if (bound !== undefined && bound !== piece) continue;
			if (!token.shared) options.secrets.set(token.text, piece);
			if (matchKiroOwn(text, end, after, done)) return true;
			if (!token.shared && bound === undefined)
				options.secrets.delete(token.text);
		}
		return fail(token.index, {
			kind: "changed prepared text",
			at: token.index,
			length: text.length - start,
		});
	};

	const matchKiroFrame = (
		open: string,
		close: string,
		at: number,
		done: (end: number) => boolean,
		closers = MAX_CLOSERS,
	): boolean => {
		const opening = layout(open);
		const closing = layout(close);
		if (!wire.startsWith(opening, at)) return false;
		let search = at + opening.length;
		for (let tried = 0; tried < closers; tried++) {
			const end = wire.indexOf(closing, search);
			if (end < 0) return false;
			if (done(end + closing.length)) return true;
			search = end + 1;
		}
		return false;
	};

	const matchKiroNode = (node: Node | undefined, from: number): boolean => {
		tick();
		const at = skip(from);
		if (!node)
			return (
				at === wire.length ||
				fail(at, { kind: "unexplained text", at, length: wire.length - at })
			);
		const { token, next } = node;
		const matchKiroRest = (end: number) => matchKiroNode(next, end);
		if ("own" in token)
			return matchKiroOwn(layout(token.own), 0, at, matchKiroRest);
		if ("any" in token)
			return token.any.some((option) => matchKiroNode(chain(option, next), at));
		if ("hostRows" in token)
			return (
				matchKiroRest(at) ||
				// Such a row ends at its first closing tag. Reading on to a later
				// one would take in a foreign message between two of these rows.
				HOST_ROWS.some(({ open, close }) =>
					matchKiroFrame(
						open,
						close,
						at,
						(end) =>
							matchKiroNode(node, end) ||
							// A reminder that names a folder with an icon can be the first
							// text the host rewrites. Its notice about that follows then.
							(piHoldsGlyphToken(wire.slice(at, end)) &&
								matchKiroFrame(
									"<glyph-tokens>",
									"</glyph-tokens>",
									skip(end),
									(behind) => matchKiroNode(node, behind),
									1,
								)),
						1,
					),
				)
			);
		if ("literal" in token) {
			const literal = layout(token.literal);
			if (wire.startsWith(literal, at))
				return matchKiroRest(at + literal.length);
		} else if ("pattern" in token) {
			token.pattern.lastIndex = at;
			const match = token.pattern.exec(wire);
			if (match) return matchKiroRest(at + match[0].length);
		} else if (matchKiroFrame(token.open, token.close, at, matchKiroRest))
			return true;
		return fail(at, { kind: "missing host row", at, length: 0 });
	};

	try {
		const first = options.hostArea
			? tokens.findIndex(
					(token) => "own" in token || "literal" in token || "open" in token,
				)
			: 0;
		// Nothing of ours is in this message, so all of it is the host's area.
		if (options.hostArea && first < 0) {
			options.onHostArea?.(wire);
			return undefined;
		}
		const nodes = chain(tokens.slice(first));
		if (!options.hostArea) {
			if (matchKiroNode(nodes, 0)) return undefined;
		} else {
			const token = tokens[first];
			const anchor =
				"own" in token
					? layout(token.own).slice(0, PROBE_UNITS)
					: layout("literal" in token ? token.literal : anchorOf(token));
			let at = wire.indexOf(anchor);
			for (let tried = 0; at >= 0 && tried < MAX_STARTS; tried++) {
				if (matchKiroNode(nodes, at)) {
					options.onHostArea?.(wire.slice(0, at));
					return undefined;
				}
				at = wire.indexOf(anchor, at + 1);
			}
			if (!failure)
				return {
					kind: "own" in token ? "missing prepared text" : "missing host row",
					at: 0,
					length: "own" in token ? token.own.length : 0,
				};
		}
	} catch (error) {
		if (error instanceof RangeError)
			return { kind: "search limit", at: Math.max(0, furthest), length: 0 };
		throw error;
	}
	return explain(wire, tokens, layout, failure, failedText);
}

function anchorOf(token: PiKiroToken): string {
	return "open" in token ? token.open : "";
}

function chain(tokens: readonly PiKiroToken[], tail?: Node): Node | undefined {
	let node = tail;
	for (let index = tokens.length - 1; index >= 0; index--)
		node = { token: tokens[index], next: node };
	return node;
}

/** Name what a differing position most likely is, for the refusal text only. */
function explain(
	wire: string,
	tokens: readonly PiKiroToken[],
	layout: (text: string) => string,
	failure: PiKiroTextFailure | undefined,
	failed: { text: string; offset: number } | undefined,
): PiKiroTextFailure {
	if (!failure) return { kind: "changed prepared text", at: 0, length: 0 };
	if (!failed) return failure;
	const { text, offset } = failed;
	const start = failure.at - offset;
	if (offset < PROBE_UNITS) {
		const others = tokens.flatMap((token) =>
			"own" in token ? [layout(token.own)] : [],
		);
		const missing = { ...failure, at: start, length: text.length };
		if (others.some((other) => other !== text && wire.startsWith(other, start)))
			return { ...missing, kind: "missing prepared text" };
		const later = wire.indexOf(text.slice(0, 4 * PROBE_UNITS), start);
		if (later > start)
			return { kind: "unexplained text", at: start, length: later - start };
		if (offset === 0) return { ...missing, kind: "missing prepared text" };
	}
	// A run replaced by other characters, with the prepared text going on
	// behind it, is what a custom entry of the user's secrets file produces.
	for (let length = 1; length <= MAX_SECRET_UNITS; length++) {
		const probe = text.slice(offset + length, offset + length + PROBE_UNITS);
		if (probe.length < 8) break;
		const resumed = wire.indexOf(probe, failure.at);
		if (resumed >= 0 && resumed - failure.at <= MAX_SECRET_UNITS)
			return {
				kind: "replaced text (Oh My Pi's secrets file has a custom replace entry, or something else swapped part of a prepared text)",
				at: failure.at,
				length: resumed - failure.at,
			};
	}
	return failure;
}
