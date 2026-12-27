import { randomUUID } from "node:crypto";
import { isProxy } from "node:util/types";
import type { TextProof } from "./text-proof";

/** What the base64 text of an inline picture says about the picture. */
export interface InlineImageCheck {
    valid: boolean;
    detected: string | undefined;
}

/** Facts that follow from the text alone, each computed at most once. */
export interface KnownTextFacts {
    /** Null when the text cannot have a proof. */
    proof?: TextProof | null;
    /** The JSON form is the text between two quotes. */
    plainJson?: boolean;
    /** The text is the base64 data. */
    base64Image?: InlineImageCheck;
    /** The text is a data URI. The check is for its data. */
    dataUriImage?: InlineImageCheck;
}

/** Shorter texts are cheaper to read again than to find. */
export const KNOWN_TEXT_MIN_UNITS = 32 * 1024;
const SAMPLES = 8;
/** Each text with the same sample costs a full comparison. */
const MAX_SAME_SAMPLE = 8;

interface KnownText {
    text: string;
    lastUse: number;
    readonly key: string;
    readonly bytes: number;
    readonly facts: KnownTextFacts;
}

/** Selects candidates only. The full comparison decides. */
function sampleKey(text: string): string {
    let key = `${text.length}`;
    for (let sample = 1; sample <= SAMPLES; sample++)
        key += `:${text.charCodeAt(Math.floor((text.length * sample) / (SAMPLES + 1)))}`;
    return key;
}

/**
 * Large texts of recent requests with the facts that are expensive to compute. A
 * chat sends all its pictures again in each request. An equal text is the proof;
 * comparing a string object with itself reads nothing. The entry keeps the newest
 * object, so a host that builds the strings again pays one comparison for each.
 */
export class KnownTexts {
    private readonly texts = new Map<string, KnownText[]>();
    /** Least recently used first. */
    private readonly order = new Set<KnownText>();
    private clock = 0;
    bytes = 0;

    constructor(private readonly maxBytes: number) {}

    /** Undefined for a short text, and for a text that the limit does not let in. */
    facts(text: string): KnownTextFacts | undefined {
        if (text.length < KNOWN_TEXT_MIN_UNITS) return undefined;
        // A refused text counts, too: otherwise the texts of ended chats would never
        // grow old, and a full store would refuse every text of a new chat.
        this.clock++;
        const key = sampleKey(text);
        const same = this.texts.get(key) ?? [];
        let entry = same.find((candidate) => candidate.text === text);
        if (!entry) {
            const bytes = 512 + 2 * text.length;
            if (same.length >= MAX_SAME_SAMPLE || !this.makeRoom(bytes)) return undefined;
            entry = { text, lastUse: 0, key, bytes, facts: {} };
            this.texts.set(key, [...(this.texts.get(key) ?? []), entry]);
            this.bytes += bytes;
        }
        entry.text = text;
        entry.lastUse = this.clock;
        this.order.delete(entry);
        this.order.add(entry);
        return entry.facts;
    }

    /**
     * Removes only texts that several requests did not use. Requests read their texts
     * in the same order, so removing the oldest one each time would remove every text
     * just before its next use.
     */
    private makeRoom(bytes: number): boolean {
        for (const entry of this.order) {
            if (this.bytes + bytes <= this.maxBytes) break;
            if (this.clock - entry.lastUse <= 64 * this.order.size) return false;
            this.order.delete(entry);
            const rest = this.texts.get(entry.key)?.filter((item) => item !== entry) ?? [];
            if (rest.length > 0) this.texts.set(entry.key, rest);
            else this.texts.delete(entry.key);
            this.bytes -= entry.bytes;
        }
        return this.bytes + bytes <= this.maxBytes;
    }
}

const knownTexts = new KnownTexts(128 * 1024 * 1024);

export function knownTextFacts(text: string): KnownTextFacts | undefined {
    return knownTexts.facts(text);
}

/** Fields that lead from a message to its attachments, in the shapes of all hosts. */
const CONTAINER_FIELDS: ReadonlySet<string> = new Set([
    "parts",
    "content",
    "state",
    "attachments",
    "result",
    "value",
    "media",
    "source",
]);
const TEXT_FIELDS: ReadonlySet<string> = new Set(["uri", "url", "data"]);
const MAX_DEPTH = 10;
const PLAIN_JSON = /^[ !#-[\]-~]*$/;
const MARK = `known-text:${randomUUID()}:`;

function isPlainJson(text: string): boolean {
    const facts = knownTextFacts(text);
    return facts !== undefined && (facts.plainJson ??= PLAIN_JSON.test(text));
}

/**
 * `node` with a mark for each known text. The same object when there is none, and for
 * a class instance or an object with `toJSON`, which the serializer must see unchanged.
 * Undefined for a proxy, an accessor or an array with a hole: a copy would read them
 * one more time. Thus the copy is made only after the check of all fields.
 */
function withMarks(node: object, texts: string[], depth: number): object | undefined {
    if (isProxy(node)) return undefined;
    if (depth > MAX_DEPTH || "toJSON" in node) return node;
    const prototype = Object.getPrototypeOf(node);
    const isArray = Array.isArray(node);
    if (prototype !== (isArray ? Array.prototype : Object.prototype) && prototype !== null)
        return node;
    const changes: [string, unknown][] = [];
    const values: unknown[] = [];
    for (const field of isArray ? Array.prototype.keys.call(node) : Object.keys(node)) {
        const property = Object.getOwnPropertyDescriptor(node, field);
        if (!property?.enumerable || !("value" in property)) return undefined;
        let value: unknown = property.value;
        if (typeof value === "string") {
            if (!isArray && TEXT_FIELDS.has(field as string) && isPlainJson(value))
                value = `${MARK}${texts.push(value) - 1}:`;
        } else if (
            value !== null &&
            typeof value === "object" &&
            (isArray || CONTAINER_FIELDS.has(field as string))
        ) {
            value = withMarks(value, texts, depth + 1);
            if (!value) return undefined;
        }
        if (isArray) values.push(value);
        if (value !== property.value) changes.push([String(field), value]);
    }
    if (changes.length === 0) return node;
    return isArray ? values : { ...node, ...Object.fromEntries(changes) };
}

function markedJson(messages: readonly unknown[]): { json: string; texts: string[] } | undefined {
    // A copy has the usual prototype and would use this method.
    if ("toJSON" in Object.prototype || "toJSON" in Array.prototype) return undefined;
    const texts: string[] = [];
    const marked = withMarks(messages, texts, 0);
    return marked && texts.length > 0 ? { json: JSON.stringify(marked), texts } : undefined;
}

/**
 * The strings that together are `JSON.stringify(messages)`, or undefined when the
 * messages hold no known text or a node that is not safe to copy. The known texts are
 * the given string objects, so the caller pays only for the text around them.
 */
export function knownTextJsonPieces(messages: readonly unknown[]): string[] | undefined {
    const marked = markedJson(messages);
    if (!marked) return undefined;
    const [first = "", ...rest] = marked.json.split(MARK);
    if (rest.length !== marked.texts.length) return undefined;
    return [
        first,
        ...rest.flatMap((part) => {
            const end = part.indexOf(":");
            return [marked.texts[Number(part.slice(0, end))] as string, part.slice(end + 1)];
        }),
    ];
}

/** `JSON.parse(JSON.stringify(messages))` that shares the known texts with `messages`. */
export function knownTextJsonCopy<T>(messages: readonly T[]): T[] | undefined {
    const marked = markedJson(messages);
    if (!marked) return undefined;
    let found = 0;
    const restore = (node: Record<string, unknown>): void => {
        for (const [field, value] of Object.entries(node)) {
            if (typeof value === "string" && value.startsWith(MARK)) {
                node[field] = marked.texts[Number(value.slice(MARK.length, -1))];
                found++;
            } else if (value && typeof value === "object") {
                restore(value as Record<string, unknown>);
            }
        }
    };
    const copy = JSON.parse(marked.json) as T[];
    restore(copy as unknown as Record<string, unknown>);
    return found === marked.texts.length ? copy : undefined;
}
